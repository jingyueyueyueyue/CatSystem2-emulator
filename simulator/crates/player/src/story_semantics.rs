//! Evidence-backed story-body semantics, independent of optional replay probes.
//! Original PE/resource identities remain narrow compatibility conditions.
use cs2_runtime::engine_identity_quirks::ReviewedEngine;
use crate::HeadlessPlayer;

pub(crate) const DAYDREAM_PE: &str = ReviewedEngine::Daydream.sha256();

#[derive(Clone, Debug, Default)]
pub(crate) struct CstStoryPosition {
    pub(crate) scene: String,
    pub(crate) loaded: u64,
    pub(crate) candidate: Option<(u64, u32, i32, i32)>,
    pub(crate) page: Option<(u64, u32, i32, i32)>,
}

impl CstStoryPosition {
    pub(crate) fn scene_name(&self) -> &str {
        &self.scene
    }

    pub(crate) fn is_scene(&self, name: &str) -> bool {
        self.scene == name
    }

    pub(crate) fn loaded_at(&self) -> u64 {
        self.loaded
    }

    pub(crate) fn loaded(name: &[u8], frame: u64) -> Self {
        let name = name
            .rsplit(|byte| matches!(byte, b'/' | b'\\'))
            .next()
            .unwrap_or_default();
        let name = name
            .strip_suffix(b".cst")
            .or_else(|| name.strip_suffix(b".CST"))
            .unwrap_or(name);
        let scene = if name.len() <= 256
            && name != b"-"
            && name
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(byte))
        {
            String::from_utf8_lossy(name).into_owned()
        } else {
            String::new()
        };
        Self {
            scene,
            loaded: frame,
            candidate: None,
            page: None,
        }
    }

    pub(crate) fn observe_wait(&mut self, frame: u64, kind: u32, group: i32, record: i32) {
        self.candidate = Some((frame, kind, group, record));
    }

    pub(crate) fn observe_page(&mut self, frame: u64, kind: u32) {
        self.page = self
            .candidate
            .take()
            .and_then(|(observed, query_kind, group, record)| {
                (observed == frame && observed >= self.loaded && query_kind == kind)
                    .then_some((frame, kind, group, record))
            });
    }

    pub(crate) fn observation_only(&self, frame: u64) -> (u64, &'static str, &str, i32, i32) {
        let (group, record) = self
            .page
            .filter(|(marked, _, group, record)| *marked < frame && *group >= 0 && *record >= 0)
            .map_or((-1, -1), |(_, _, group, record)| (group, record));
        (frame, "active", &self.scene, group, record)
    }

    pub(crate) fn settled_body_record(&self, frame: u64) -> Option<(u64, i32, i32)> {
        let (marked, kind, group, record) = self.page?;
        (self.candidate.is_none() && kind == 0x02 && self.loaded <= marked && marked < frame
            && group >= 0 && record >= 0).then_some((marked, group, record))
    }

    pub(crate) fn island_replay_wait(&self, frame: u64) -> Option<(u32, i32, i32, bool)> {
        let (marked, kind, group, record) = self.page?;
        if let Some((observed, next_kind, next_group, next_record)) = self.candidate
            && (next_kind, next_group, next_record) != (kind, group, record)
        {
            return (kind == 0x03 && next_kind == 0x02
                && marked < observed && observed < frame
                && next_group > group && next_record > record)
                .then_some((next_kind, next_group, next_record, true));
        }
        (marked < frame).then_some((kind, group, record, false))
    }
}


impl HeadlessPlayer {
    pub(super) fn write_cst_runtime_diagnostic(&self, out: &mut String) {
        use std::fmt::Write;

        for (id, context) in self.cst_contexts.iter().take(8) {
            let story = &context.story;
            let _ = writeln!(out, "cst id={id} scene={:?} loaded={} candidate={:?} page={:?}",
                story.scene.chars().take(120).collect::<String>(), story.loaded, story.candidate, story.page);
        }
    }
}


pub(crate) mod story_trace_10 {
use cs2_runtime::engine_identity_quirks::ReviewedEngine;
use crate::{ScriptTextEncoding, cst_context_native::{CstBodySource,CstSourceProbe,CstTextOrigins}, particle_plugin_digest::sha256};
use cs2_script::FesProgram;
pub(crate) const PE: &str = ReviewedEngine::Djibril.sha256();
pub(crate) const CST: &str = "53c269463eb31817ef041755c3f45a52443107353a2b6d919bd231df2fed66dd";
const MESWND: &str = "d7e196be3192489a0754989f9a9c5ed58588a6aa6a052b0e12d80fe6b2348ba7";
pub(crate) fn opening_scene(context: &crate::CstContextState) -> bool {
    context.story.is_scene("OP01") && context.encoding == ScriptTextEncoding::Cp932
        && context.localization.is_none()
}
pub(crate) fn verified_meswnd(resources: &crate::ResourceIndex, program: &FesProgram) -> bool {
    const SIZE: usize = 5116;
    let Ok(names) = resources.category_names(b"fes", "meswnd") else { return false; };
    let Some(candidate) = names.iter().find_map(|name| resources.find(name)) else { return false; };
    let Ok(Some(bytes)) = resources.read_candidate_bounded(candidate, SIZE) else { return false; };
    bytes.len() == SIZE && sha256(&bytes) == MESWND
        && FesProgram::parse(&bytes).is_ok_and(|actual| &actual == program)
}
pub(crate) fn source_read(origins: &CstTextOrigins, source: CstBodySource, since: u64, through: u64) -> bool {
    origins.source_record_observations(source.context_handle).iter().any(|entry| {
        entry.probe == CstSourceProbe::Djibril10 && entry.source == source
            && entry.native == 327 && entry.kind == 0x20 && entry.body_tagged && !entry.localized
            && entry.stored_codec == ScriptTextEncoding::Cp932 && entry.output_codec == ScriptTextEncoding::Cp932
            && entry.raw_bytes > 0 && entry.raw_bytes == entry.output_bytes
            && since <= entry.frame && entry.frame <= through
    })
}
}


pub(crate) mod story_trace_14 {
use cs2_runtime::engine_identity_quirks::ReviewedEngine;

pub(crate) const PE: &str = ReviewedEngine::GrisaiaFruit.sha256();
pub(crate) const OP_CST: &str = "2596c7c430dabed8e1e3144c50c4b8672b59b1d452e4b92b7e18cf0c9f409817";
}


pub(crate) mod story_trace_15 {
use cs2_runtime::engine_identity_quirks::ReviewedEngine;
use crate::{CstContextState,ResourceIndex,ScriptTextEncoding,cst_context_native::CstBodySource,particle_plugin_digest::sha256};
use cs2_script::FesProgram;
pub(crate) const PE: &str = ReviewedEngine::GrisaiaLabyrinth.sha256();
pub(crate) const MESWND: (usize, &str) =
    (4282, "df7a762af66600a4a3b88ae8b3ec3a24345a2f6d4522fdd3741f4aad9b428905");
const FIRST_BODY: &str = "f24a27f1b25913d93a35eef4d034738f381d9dca401075f6a53d0ca36eceb822";
const SECOND_BODY: &str = "de7bb881ec44615efba5005165d0226093ebace3839611e53f8cbe872db43942";
pub(crate) fn opening_scene(context: &CstContextState) -> bool {
    context.story.is_scene("yum_h01")
        && context.encoding == ScriptTextEncoding::Cp932 && context.localization.is_none()
}
pub(crate) fn first_body(context: &CstContextState, source: CstBodySource) -> bool {
    (source.group, source.absolute_record) == (0, 6)
        && opening_body(context, source, 0, 7)
}
fn opening_body(context: &CstContextState, source: CstBodySource, group: i32, wait: i32) -> bool {
    let (absolute_record, hash) = match (group, wait) {
        (0, 7) => (6, FIRST_BODY),
        (1, 9) => (8, SECOND_BODY),
        (2, 11) => (10, "b3270831c388787931a7844d3dfe9f7237bdba7de5fd11e05ea1a88b646ef145"),
        (3, 13) => (12, "b53a0f579523cbbe9621723917b66a7e57025a9d1c8b6f3fa197ed4fae56e86e"),
        (4, 15) => (14, "62a27a6edf426186385c67347d7c66cdd1112ffcd1a7913dc074b69953f401a2"),
        (5, 17) => (16, "d35deedfed9c76731531ed3c4cdca0678f124f84ef0398469844a4f762bc9ec9"),
        (6, 19) => (18, "30f7b9b6f96c8961a3b946ecc94a688a617e88373f2ebeb30e6c187559421378"),
        (7, 38) => (37, "33a0d72c5066a5d77ec8477055b44c5eb298c42dc5397b8f8f7e52fc9089962a"),
        (8, 41) => (40, "537cb5c446a3a18ccb747c412a48faef9a28a6157cdf6e859e402c4de8b0c262"),
        _ => return false,
    };
    let Some(document) = context.document.as_ref() else { return false; };
    let Some(range) = document.inputs.get(group as usize) else { return false; };
    opening_scene(context) && source.load_id != 0 && source.group == group
        && source.absolute_record == absolute_record
        && range.contains(&absolute_record) && range.contains(&(wait as usize))
        && document.records.get(wait as usize).is_some_and(|record| record.kind == 0x02)
        && document.records.get(absolute_record)
            .is_some_and(|record| record.kind == 0x20 && sha256(&record.text) == hash)
}
pub(crate) fn verified_meswnd(resources: &ResourceIndex, program: &FesProgram) -> Option<()> {
    let (size, digest) = MESWND;
    let names = resources.category_names(b"fes", "meswnd").ok()?;
    let candidate = names.iter().find_map(|name| resources.find(name))?;
    let bytes = resources.read_candidate_bounded(candidate, size).ok()??;
    (bytes.len() == size && sha256(&bytes) == digest
        && &FesProgram::parse(&bytes).ok()? == program).then_some(())
}
}


pub(crate) mod story_trace_18 {
use cs2_runtime::engine_identity_quirks::ReviewedEngine;

pub(crate) const PE: &str = ReviewedEngine::Campanella.sha256();
pub(crate) const CST: &str = "22d8aef073b8d125bad43817274c77765d0665bfd3224598f1f5fb0ae3905e62";
pub(crate) const LOCALIZED_CST: &str = "a46748a49c7970fc13a19f0b3522b59523a3be78a51bb19ee0ba0932e7d86b27";
pub(crate) fn page_records(localized: bool, group: i32) -> Option<(i32, &'static [usize])> {
    const ORIGINAL: [(i32, &[usize]); 10] = [
        (90, &[88, 89]), (95, &[92]), (98, &[96, 97]), (100, &[99]), (112, &[102]),
        (115, &[113, 114]), (118, &[116, 117]), (121, &[119, 120]), (124, &[122, 123]),
        (126, &[125]),
    ];
    const LOCALIZED: [(i32, &[usize]); 10] = [
        (94, &[92]), (99, &[96]), (102, &[100]), (104, &[103]), (116, &[106]),
        (119, &[117]), (122, &[120]), (125, &[123]), (128, &[126]), (130, &[129]),
    ];
    let pages = if localized { &LOCALIZED } else { &ORIGINAL };
    pages.get(usize::try_from(group).ok()?).copied()
}
}


pub(crate) mod story_trace_12 {
use cs2_runtime::engine_identity_quirks::ReviewedEngine;
pub(crate) const PE: &str = ReviewedEngine::Hatsumira.sha256();
pub(crate) const CST: &str = "9911a9f8daecd80062fe4fcdf3f438845b5ecafdf55c1292a97ce18cd0233087";
pub(crate) const POST_OP_CST: &str = "6fc067e685d21ec1e19d59e62c040d7d3364f6f4a1b3d987d7b845b038ac3bbb";
pub(crate) const STARTUP: &str = "kcs.int/main.kcs";
pub(crate) const SSCRIPT_CODE: &str = "cb6cbd257ae3986337adc791d8191fa3833ef164f9cfd20b22c706acfc5b4af9";
pub(crate) const MESWND: &str = "9a720b45d68f7014f52d5a8c78cd6c0b18ab3dacc0f9c99b9aab280efc2fbea4";
const OP001_WAITS: [(i32, usize); 62] = [
    (69, 68), (72, 71), (92, 91), (100, 99), (109, 108), (148, 147),
    (151, 150), (154, 153), (157, 156), (161, 160), (164, 163), (167, 166),
    (170, 169), (174, 173), (179, 178), (195, 194), (206, 205), (210, 209),
    (214, 213), (218, 217), (222, 221), (226, 225), (230, 229), (237, 236),
    (241, 240), (245, 244), (249, 248), (253, 252), (257, 256), (261, 260),
    (279, 276), (301, 300), (306, 305), (318, 317), (322, 321), (341, 333),
    (348, 347), (380, 359), (384, 383), (406, 395), (410, 409), (422, 421),
    (426, 425), (448, 437), (452, 451), (464, 463), (468, 467), (480, 479),
    (484, 483), (496, 495), (500, 499), (512, 511), (562, 561), (567, 566),
    (579, 578), (583, 582), (591, 587), (596, 595), (601, 600), (613, 612),
    (616, 615), (619, 618),
];
const POST_OP_WAITS: [(i32, usize); 11] = [
    (42, 41), (46, 45), (51, 50), (55, 54), (60, 59), (64, 63),
    (69, 68), (73, 72), (78, 77), (82, 81), (90, 86),
];
pub(crate) fn op001_records(group:i32)->Option<(i32,usize)>{OP001_WAITS.get(usize::try_from(group).ok()?).copied()}
pub(crate) fn post_op_records(group:i32)->Option<(i32,usize)>{POST_OP_WAITS.get(usize::try_from(group).ok()?).copied()}
}


pub(crate) mod kanmi {
use cs2_runtime::engine_identity_quirks::ReviewedEngine;
const SCENE: &str = "sc01";
const SUCCESSOR: &str = "sc02";
const POST_OPENING: &str = "sc03";
const SC03_WAITS: [i32; 6] = [7, 10, 20, 27, 29, 36];
const SC01_WAITS: [i32; 294] = [
    41, 43, 45, 47, 49, 51, 53, 78, 80, 83, 85, 87,
    89, 91, 93, 96, 98, 100, 102, 118, 120, 122, 124, 126,
    128, 130, 132, 134, 141, 144, 146, 152, 154, 161, 164, 179,
    182, 189, 196, 199, 208, 211, 214, 221, 223, 225, 228, 235,
    242, 245, 249, 256, 258, 260, 263, 270, 277, 280, 284, 287,
    294, 297, 304, 306, 308, 315, 318, 325, 328, 335, 353, 363,
    366, 376, 379, 386, 389, 396, 399, 406, 409, 416, 420, 423,
    425, 427, 429, 431, 434, 441, 444, 447, 454, 456, 458, 461,
    468, 475, 478, 485, 492, 495, 502, 505, 512, 519, 522, 529,
    532, 535, 542, 544, 546, 548, 552, 555, 562, 565, 572, 579,
    582, 585, 592, 595, 603, 610, 613, 620, 627, 630, 637, 643,
    645, 647, 665, 667, 675, 678, 681, 688, 695, 698, 705, 712,
    715, 722, 725, 732, 735, 742, 745, 747, 749, 751, 758, 761,
    768, 771, 778, 781, 791, 793, 796, 806, 809, 816, 819, 826,
    833, 836, 838, 840, 847, 850, 857, 860, 867, 870, 872, 890,
    895, 897, 899, 901, 904, 907, 925, 927, 929, 931, 933, 935,
    937, 939, 942, 944, 946, 949, 951, 953, 955, 958, 962, 964,
    966, 969, 971, 983, 993, 1002, 1004, 1029, 1031, 1033, 1035, 1037,
    1049, 1051, 1054, 1058, 1061, 1063, 1065, 1067, 1070, 1072, 1076, 1087,
    1097, 1100, 1112, 1114, 1117, 1121, 1124, 1128, 1130, 1134, 1136, 1138,
    1142, 1145, 1149, 1152, 1156, 1159, 1164, 1167, 1171, 1174, 1178, 1182,
    1185, 1189, 1192, 1196, 1198, 1200, 1203, 1207, 1210, 1214, 1217, 1220,
    1223, 1227, 1230, 1232, 1235, 1239, 1242, 1246, 1248, 1256, 1259, 1261,
    1263, 1267, 1270, 1274, 1277, 1285, 1288, 1292, 1295, 1299, 1303, 1306,
    1314, 1316, 1318, 1320, 1322, 1324,
];
const SC02_WAITS: [i32; 265] = [
    10, 12, 15, 22, 29, 32, 39, 42, 49, 52, 55, 57,
    64, 67, 75, 78, 81, 96, 109, 112, 115, 125, 132, 135,
    145, 147, 149, 156, 159, 166, 169, 176, 183, 186, 193, 196,
    203, 206, 213, 220, 223, 226, 233, 236, 243, 250, 257, 260,
    267, 270, 277, 284, 287, 289, 291, 293, 300, 303, 310, 313,
    320, 323, 325, 328, 335, 338, 348, 351, 361, 363, 365, 367,
    396, 404, 407, 416, 418, 420, 427, 430, 437, 440, 447, 450,
    457, 460, 467, 470, 477, 480, 489, 508, 516, 519, 523, 526,
    530, 533, 540, 543, 547, 562,
    565, 569, 573, 577, 581, 588, 594, 598, 601, 605, 608, 610,
    612, 616, 623, 627, 630, 634, 638, 645, 649, 653, 656, 661,
    663, 665, 667, 670, 677, 680, 687, 690, 694, 698, 705, 707,
    722, 741, 743, 746, 748, 750, 753, 755, 780, 783, 790, 793,
    800, 803, 810, 813, 820, 823, 830, 833, 840, 847, 865, 867,
    870, 872, 874, 876, 879, 881, 883, 885, 903, 905, 925, 929,
    932, 936, 940, 943, 947, 951, 953, 955, 957, 960, 985, 987,
    989, 991, 993, 1007, 1023, 1025, 1032, 1035, 1037, 1039, 1042, 1044,
    1052, 1058, 1061, 1080, 1087, 1105, 1107, 1109, 1112, 1120, 1124, 1127,
    1130, 1138, 1146, 1154, 1157, 1159, 1167, 1175, 1179, 1182, 1190, 1194,
    1197, 1205, 1209, 1213, 1217, 1221, 1223, 1226, 1229, 1237, 1241, 1244,
    1247, 1250, 1258, 1262, 1270, 1278, 1281, 1283, 1285, 1287, 1290, 1298,
    1306, 1309, 1312, 1320, 1324, 1327, 1335, 1339, 1341, 1343, 1345, 1348,
    1351, 1359, 1371, 1373, 1375, 1377, 1379,
];
pub(crate) const SSCRIPT_CODE: &str = "7a068090a8d37c7a446a74e98448458e3d6ed75d94bb1a00022eaeb07d7a3921";
    pub fn scene_waits(scene: &str) -> &'static [i32] {
        match scene {
            SCENE => &SC01_WAITS,
            SUCCESSOR => &SC02_WAITS,
            POST_OPENING => &SC03_WAITS,
            _ => &[],
        }
    }
    pub fn body_record(scene: &str, group: i32, wait: i32) -> Option<usize> {
        let expected = *scene_waits(scene).get(usize::try_from(group).ok()?)?;
        if expected != wait {
            return None;
        }
        Some(match (scene, group) {
            (SUCCESSOR, 101) => 560,
            (SUCCESSOR, 201) => 1076,
            (SUCCESSOR, 202) => 1083,
            (SUCCESSOR, 203) => 1102,
            _ => wait as usize - 1,
        })
    }
}


pub(crate) mod rebellions {
use cs2_runtime::engine_identity_quirks::ReviewedEngine;
use cs2_script::{FesProgram,KcsProgram};
use crate::{particle_plugin_digest::sha256,fes_tasks::REBELLIONS_NOVEL_FES};
const SCENE: &str = "A_01_01";
const SECOND_SCENE: &str = "A_01_02";
const THIRD_SCENE: &str = "A_01_03";
const OPENING_WAITS: [i32; 123] = [
    13, 15, 26, 30, 32, 34, 38, 40, 42, 44, 48, 58,
    61, 150, 152, 154, 158, 160, 162, 166, 168, 170, 172, 174,
    178, 180, 189, 211, 213, 215, 220, 222, 225, 228, 232, 234, 236,
    238, 243, 245, 247, 249, 266, 268, 270, 278, 282, 301, 308,
    310, 312, 316, 318, 320, 322, 326, 337, 353, 355, 363, 365,
    367, 373, 375, 377, 379, 385, 395, 397, 401, 403, 405, 413,
    423, 425, 429, 441, 443, 445, 447, 449, 464, 466, 469, 471,
    475, 478, 487, 491, 493, 495, 497, 510, 512, 514, 517, 523,
    525, 527, 529, 531, 537, 540, 542, 548, 550, 552, 554, 556,
    567, 569, 571, 573, 575, 577, 579, 583, 585, 587, 593, 606,
    608, 610,
];
const SECOND_WAITS: [i32; 89] = [
    85, 89, 93, 104, 107, 110, 112, 119, 122, 124, 127, 129, 134, 138, 142, 147,
    149, 151, 153, 159, 163, 165, 175, 177, 190, 194, 198, 207, 209, 211, 306, 308,
    311, 323, 325, 327, 329, 335, 337, 339, 345, 347, 349, 351, 353, 359, 364, 366,
    368, 370, 372, 374, 382, 385, 387, 393, 395, 401, 407, 409, 421, 431, 447, 463,
    465, 467, 469, 473, 484, 486, 488, 494, 500, 508, 528, 537, 539, 543, 550, 552,
    554, 560, 562, 564, 571, 573, 575, 577, 583,
];
const THIRD_WAITS: [i32; 3] = [88, 90, 97];
const SSCRIPT_CODE: &str = "508090f8d1f1716e69c42101e298802f5b0d706474161b4790a1a084883a2ccc";
const SSCRIPT_DATA: &str = "8440cbf74c6949b050ed0ad39baadb4f43238192d4d50fd924ad09d1327a1599";
    pub fn scene_waits(scene: &str) -> &'static [i32] {
        match scene {
            SCENE => &OPENING_WAITS,
            SECOND_SCENE => &SECOND_WAITS,
            THIRD_SCENE => &THIRD_WAITS,
            _ => &[],
        }
    }
pub(crate) fn verified_sscript(program: &KcsProgram) -> bool {
    program.code.len() == 826_331 && program.data.len() == 416_746 && program.stack_size == 10240
        && sha256(&program.code) == SSCRIPT_CODE && sha256(&program.data) == SSCRIPT_DATA
}
    pub(crate) fn verified_novel_fes(
        resources: &cs2_runtime::ResourceIndex, program: &FesProgram,
    ) -> Option<&'static str> {
        REBELLIONS_NOVEL_FES.into_iter().find_map(|(member, size, digest)| {
            let names = resources.category_names(b"fes", member).ok()?;
            let candidate = names.iter().find_map(|name| resources.find(name))?;
            let bytes = resources.read_candidate_bounded(candidate, size).ok()??;
            (sha256(&bytes) == digest && FesProgram::parse(&bytes).ok()? == *program).then_some(member)
        })
    }
}


pub(crate) mod legacy_story_wait {
use cs2_runtime::engine_identity_quirks::ReviewedEngine;
    use crate::{cst_context_native::CstSourceProbe,particle_plugin_digest::sha256};
    pub(crate) fn cst_probe_04_06(pe:Option<&str>,member:&str,bytes:&[u8])->Option<CstSourceProbe>{
        let (stem,extension)=member.rsplit_once('.')?;
        if !extension.eq_ignore_ascii_case("cst"){return None;}
        let (scene,digest,probe)=match ReviewedEngine::from_sha256(pe?)? {
            ReviewedEngine::Yukikoi =>
                ("__tar01","7acf10b32a2184fbadd42544b01b8b0eeb0254ad109dd9bb653a80c67102922d",CstSourceProbe::Yukikoi),
            ReviewedEngine::Kokonatsu if stem.eq_ignore_ascii_case("C02_01") =>
                ("C02_01","40e66b54ddf95e209a8fca215374ad273cc9ce4a97fe868c8ac99dc09062b04d",CstSourceProbe::KokonatsuC02),
            ReviewedEngine::Kokonatsu =>
                ("C01_01","0e65ce910fc3068cd42f0d968bb72d67c3451dfdf1d323e5451b76c334623e8e",CstSourceProbe::Kokonatsu),
            _=>return None,
        };
        (stem.eq_ignore_ascii_case(scene)&&sha256(bytes)==digest).then_some(probe)
    }
}
