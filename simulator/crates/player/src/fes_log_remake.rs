//! Resource producer for the Unicode LOGSTRING remake receiver.
//! Recovered from Yukikoi 63de0e14: 2d87e0 -> 2bed60 -> 28d390.
//! This is not the clear/append history-import protocol of ordinary1034.
use super::*;
use cs2_formats::CstlTable;
use cs2_script::CstDocument;
use crate::cst_context_native::repair_routed_scene_text;
use std::{cell::RefCell, sync::Arc};

#[derive(Clone)]
struct Scene {
    document: Arc<CstDocument>,
    localization: Option<Arc<CstlTable>>,
    encoding: ScriptTextEncoding,
}

type ParsedResources<T> = RefCell<VecDeque<(Arc<Vec<u8>>, Arc<T>)>>;

#[derive(Default)]
pub(crate) struct RemakeCache {
    documents: ParsedResources<CstDocument>,
    localization: ParsedResources<CstlTable>,
}

#[derive(Clone, cs2_runtime::graph_serde::Serialize, cs2_runtime::graph_serde::Deserialize)]
#[serde(crate = "cs2_runtime::graph_serde")]
pub(in crate::fes_text) struct PendingRemake {
    offset: usize,
    block: Vec<u8>,
    banks: VecDeque<Key>,
    current: Option<RemakeBank>,
}

impl PendingRemake {
    pub(in crate::fes_text) fn valid_for(&self, owner: u32) -> bool {
        self.banks.len() <= MAX_BANKS && self.banks.iter().all(|(id, name, index)| {
            *id == owner && (1..=31).contains(&name.len()) && !name.contains(&0) && *index >= 0
        }) && self.current.as_ref().is_none_or(|current| {
            current.handle != 0 && current.language.as_deref().is_none_or(valid_language)
        })
    }
}

#[derive(Clone, cs2_runtime::graph_serde::Serialize, cs2_runtime::graph_serde::Deserialize)]
#[serde(crate = "cs2_runtime::graph_serde")]
struct RemakeBank {
    handle: u32,
    language: Option<String>,
    // A checkpoint retains the already evaluated language and bank. On
    // restore the uncommitted rows are rebuilt from the restored Backlog.
    #[serde(skip)]
    stage: Option<Arc<BacklogRemake>>,
}

#[derive(Clone)]
struct BacklogRemake {
    history_identity: Arc<()>,
    rows: Vec<Option<Vec<u8>>>,
    names: BTreeMap<usize, Vec<u8>>,
    scenes: BTreeMap<u32, Scene>,
    first_rows: BTreeMap<usize, usize>,
    total: usize,
}

// Compare selected bytes so a new explicit preload, fallback candidate or
// loose replacement takes effect without introducing another content digest.
fn parse_cached<T, E>(
    cache: &ParsedResources<T>, bytes: Arc<Vec<u8>>, parse: impl FnOnce(&[u8]) -> std::result::Result<T, E>,
) -> std::result::Result<Arc<T>, E> {
    let mut cache = cache.borrow_mut();
    if let Some((_, parsed)) = cache.iter().find(|(source, _)| Arc::ptr_eq(source, &bytes) || **source == *bytes) {
        return Ok(Arc::clone(parsed));
    }
    let value = Arc::new(parse(&bytes)?);
    if bytes.len() <= 1024 * 1024 {
        if cache.len() == 8 { cache.pop_front(); }
        cache.push_back((bytes, Arc::clone(&value)));
    }
    Ok(value)
}

/// Called with the live text store taken out of DataServices. Bank and language
/// expressions are evaluated once, in receiver order, including broadcasts.
pub(crate) fn apply(
    host: &mut LoggingHost<'_>, store: &mut FesTextStore, owner: u32,
    command: &FesDriverCommand, driver: &mut FesScriptDriver,
    shared: &mut ExpressionState,
) -> Result<Option<bool>> {
    if command.parameters.get(1).map(Vec::as_slice) != Some(b"remake".as_slice()) {
        return Ok(None);
    }
    let mut pending = if let Some(pending) = store.remakes.remove(&owner) {
        if pending.offset != command.offset || pending.block != command.context.block {
            bail!("LOGSTRING remake continuation changed its invocation");
        }
        pending
    } else {
        let Some(target) = command.parameters.first() else { return Ok(None) };
        let (name, selection) = split_target(target)?;
        let all = store.keys(owner, name, None);
        if !all.iter().any(|key| store.banks[key].log.is_some()) { return Ok(None); }
        let selection = selection.map(|source|
            driver.evaluate_parameter(source, command.context.current, shared)).transpose()?;
        let keys = store.keys(owner, name, selection);
        if keys.is_empty() {
            driver.fallback_command(command, shared)?;
            return Ok(Some(true));
        }
        PendingRemake {
            offset: command.offset, block: command.context.block.clone(), banks: keys.into(), current: None,
        }
    };
    loop {
        if let Some(current) = &mut pending.current {
            if !remake_backlog(host, current)? {
                store.remakes.insert(owner, pending);
                return Ok(Some(false));
            }
            let handle = current.handle;
            // Preserve projection and voice metadata while invalidating every
            // view of the same Backlog once its new rows are committed.
            for bank in store.banks.values_mut() {
                if let Some(log) = &mut bank.log && log.handle == handle { log.redraw = true; }
            }
            pending.current = None;
        } else {
            let Some(key) = pending.banks.pop_front() else { return Ok(Some(true)) };
            pending.current = select_bank(host, store, &key, command, driver, shared)?;
        }
        if (pending.current.is_some() || !pending.banks.is_empty()) && crate::host_work_budget::should_yield() {
            store.remakes.insert(owner, pending);
            return Ok(Some(false));
        }
    }
}

fn select_bank(
    host: &mut LoggingHost<'_>, store: &FesTextStore, key: &Key,
    command: &FesDriverCommand, driver: &mut FesScriptDriver, shared: &mut ExpressionState,
) -> Result<Option<RemakeBank>> {
    // The receiver checks kind38 before fetching either argument.
    let Some(bank) = store.banks.get(key).filter(|bank| bank.message.encoding() == MessageEncoding::Unicode)
        else { return Ok(None) };
    let Some(log) = &bank.log else { return Ok(None) };
    let language = language_argument(host, command.parameters.get(2), driver, shared)?;
    let subtitle = language_argument(host, command.parameters.get(3), driver, shared)?;
    let unavailable = if subtitle.is_some() {
        Some("independent subtitle row surfaces are unavailable")
    } else if language.as_deref().is_some_and(|name| !valid_language(name)) {
        Some("language name exceeds its CP932 buffer")
    } else {
        None
    };
    if let Some(reason) = unavailable {
        host.data_services.note_text_decode(host.observation.events, host.observation.frame,
            format!("LOGSTRING remake skipped offset={:#x}: {reason}", command.offset));
        return Ok(None);
    }
    Ok((log.handle != 0).then_some(RemakeBank { handle: log.handle, language, stage: None }))
}

fn valid_language(name: &str) -> bool {
    let (bytes, _, errors) = encoding_rs::SHIFT_JIS.encode(name);
    !errors && bytes.len() < 64 && !bytes.contains(&0)
}

fn language_argument(
    host: &LoggingHost<'_>, source: Option<&Vec<u8>>,
    driver: &mut FesScriptDriver, shared: &mut ExpressionState,
) -> Result<Option<String>> {
    let Some(source) = source else { return Ok(None) };
    let value = driver.evaluate_parameter(source, 0, shared)? as u32;
    // The original lookup uses the configured wide prefix, then CP932, not a
    // CSTL table index. Invalid (also -1) is a null language, with no fallback.
    host.data_services.language.platform.declared_cstl_name(value)
}

fn remake_backlog(host: &mut LoggingHost<'_>, bank: &mut RemakeBank) -> Result<bool> {
    let log = host.storage.backlogs.get(&bank.handle)
        .context("LOGSTRING remake requires its original live Backlog handle")?;
    let mut progress = bank.stage.take().map(Arc::unwrap_or_clone).unwrap_or_else(|| BacklogRemake {
        history_identity: Arc::clone(log.history_identity()), rows: Vec::new(), names: BTreeMap::new(),
        scenes: BTreeMap::new(), first_rows: BTreeMap::new(), total: 0,
    });
    if !Arc::ptr_eq(&progress.history_identity, log.history_identity()) {
        bail!("LOGSTRING remake Backlog history changed before the rows were committed");
    }
    let line_count = log.lines().len();
    while progress.rows.len() < line_count {
        let index = progress.rows.len();
        let log = &host.storage.backlogs[&bank.handle];
        let absolute_segment = log.lines()[index].segment;
        let row = if absolute_segment == u32::MAX {
            None
        } else {
            let segment = absolute_segment.wrapping_sub(log.segment_start()) as usize;
            let text = if let Some(&first) = progress.first_rows.get(&segment) {
                progress.rows[first].as_ref().context("LOGSTRING remake row was not staged")?.clone()
            } else if let Some(language) = &bank.language {
                let entry = log.segments().get(segment).context("LOGSTRING remake row has no retained segment")?;
                let (source, input) = (entry.source, entry.input);
                let source_name = log.sources().get(source as usize)
                    .context("LOGSTRING remake segment has no retained source")?;
                if let std::collections::btree_map::Entry::Vacant(scene) = progress.scenes.entry(source) {
                    scene.insert(load_scene(host, source_name)?);
                }
                let (text, name) = read_input_with_recovery(&progress.scenes[&source], input as usize, language,
                    |record, codec, bad_at| {
                        host.data_services.note_text_decode(host.observation.events, host.observation.frame, format!(
                            "LOGSTRING remake source={:?} input={input} record={record} codec={codec:?} bad_at={bad_at}",
                            String::from_utf8_lossy(source_name),
                        ));
                    })?;
                if let Some(name) = name { progress.names.insert(segment, name); }
                progress.first_rows.insert(segment, index);
                text
            } else {
                // Null main clears the existing main row. No scene-language
                // index or current global language is substituted for it.
                Vec::new()
            };
            progress.total = progress.total.checked_add(text.len()).filter(|&n| n <= MAX_TEXT_BYTES)
                .context("LOGSTRING remade rows exceed 64 MiB")?;
            Some(text)
        };
        progress.rows.push(row);
        // Loading a new scene is one boundary. Long sequences of rows from
        // a cached scene also give the interactive host a scheduling point.
        if crate::host_work_budget::should_yield() {
            bank.stage = Some(Arc::new(progress));
            return Ok(false);
        }
    }
    host.storage.backlogs.get_mut(&bank.handle).context("LOGSTRING remake lost its live Backlog")?
        .replace_remade_rows(progress.rows, progress.names.into_iter().collect())?;
    Ok(true)
}

fn load_scene(host: &LoggingHost<'_>, source: &[u8]) -> Result<Scene> {
    let (resolved, resource) = host.cst_resource_with_source(b"scene", source)?
        .context("LOGSTRING remake source CST is unavailable; retained history is unchanged")?;
    let cache = &host.data_services.fes_log_remake;
    let mut document = parse_cached(&cache.documents, Arc::clone(&resource.bytes), CstDocument::parse)
        .context("LOGSTRING remake source CST is malformed")?;
    let encoding = host.cst_scene_encoding_override_with_document(&resource, Some(&document))
        .unwrap_or(host.execution.text_encoding);
    if matches!(resource.source.location, cs2_runtime::ResourceLocation::Archive { .. })
        && document.records.iter().any(|record| (0x81..=0xfe).contains(&record.kind))
    {
        repair_routed_scene_text(host.resources, &resource, Arc::make_mut(&mut document));
    }
    let mut adjacent = resolved;
    if let Some(dot) = adjacent.rfind('.').filter(|&dot|
        adjacent[..dot].rfind(['/', '\\']).is_none_or(|slash| slash < dot)) {
        adjacent.truncate(dot);
    }
    adjacent.push_str(".cstl");
    let parse_localization = |bytes| parse_cached(&cache.localization, bytes,
        |bytes| CstlTable::parse_prefix(bytes).map(|(table, _)| table));
    let localization = if host.resources.game_language() == cs2_runtime::resource_router::GameLanguage::Automatic {
        host.cst_read_localization_with(&adjacent, |resource| {
            parse_localization(Arc::clone(&resource.bytes))
                .map_err(|_| crate::native_state_error("CST adjacent localization table is malformed"))
        })?.map(|(_, table)| table)
    } else {
        host.backlog_read(&adjacent, false)?
            .map(|bytes| parse_localization(Arc::new(bytes)))
            .transpose().context("LOGSTRING remake adjacent CSTL is malformed")?
    };
    Ok(Scene { document, localization, encoding })
}

fn read_input_with_recovery(
    scene: &Scene, input: usize, language: &str,
    mut warn: impl FnMut(usize, ScriptTextEncoding, usize),
) -> Result<(Vec<u8>, Option<Vec<u8>>)> {
    let Some(range) = scene.document.inputs.get(input) else { return Ok((Vec::new(), None)) };
    // A missing binding uses base CST; an existing binding with empty/missing
    // name, message or fragment stays empty. Do not use choice-menu fallback.
    let bound = scene.localization.as_ref().filter(|table|
        table.languages.iter().any(|name| name == language));
    let mut text = Vec::new();
    let mut name = None;
    let mut fragment = 0;
    for (ordinal, record) in scene.document.records[range.clone()].iter().enumerate() {
        let mut base_utf8 = || {
            let (text, bad_at) = scene.encoding.decode_message(crate::trim_nul(&record.text));
            if let Some(bad_at) = bad_at { warn(ordinal, scene.encoding, bad_at); }
            text
        };
        let mut value = match record.kind {
            0x20 => {
                let value = if let Some(table) = bound {
                    table.segment(language, input, fragment).unwrap_or("").to_owned()
                } else { base_utf8() };
                fragment += 1;
                value
            }
            0x21 => {
                if let Some(table) = bound {
                    table.message(language, input).map_or("", |message| &message.name).to_owned()
                } else { base_utf8() }
            }
            _ => continue,
        };
        if let Some(offset) = value.find('\0') {
            warn(ordinal, ScriptTextEncoding::Utf8, offset);
            value = value.replace('\0', "\u{fffd}");
        }
        const RECORD_LIMIT: usize = 2048;
        if value.len() >= RECORD_LIMIT {
            let keep = value.floor_char_boundary(RECORD_LIMIT - 1 - '\u{fffd}'.len_utf8());
            warn(ordinal, ScriptTextEncoding::Utf8, keep);
            value.truncate(keep);
            value.push('\u{fffd}');
        }
        if record.kind == 0x21 {
            name = Some(value.into_bytes());
            continue;
        }
        // The actual body drops repeated leading literal \\r from each
        // message, then concatenates. It neither rewraps nor changes line ids.
        let mut bytes = value.as_bytes();
        while bytes.starts_with(b"\\r") { bytes = &bytes[2..]; }
        if text.len().checked_add(bytes.len()).is_none_or(|n| n > MAX_TEXT_BYTES) {
            bail!("LOGSTRING remade input exceeds 64 MiB");
        }
        text.extend_from_slice(bytes);
    }
    Ok((text, name))
}

#[cfg(test)]
fn read_input(scene: &Scene, input: usize, language: &str) -> Result<(Vec<u8>, Option<Vec<u8>>)> {
    read_input_with_recovery(scene, input, language, |_, _, _| {})
}

#[test]
fn log_remake_slices_keep_live_history_atomic_and_restore_the_evaluated_bank() -> Result<()> {
    use cs2_runtime::backlog::{Backlog, Settings};
    use cs2_runtime::object_graph::{decode_component, encode_component};
    use std::{path::Path, time::Duration};

    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let saves = crate::tests::TempDir::new();
    let mut player = crate::HeadlessPlayer::open_with_save_root(root, &saves.0)?;
    let handle = 12;
    let mut history = Backlog::new(Settings { space: 1, ..Settings::default() })?;
    history.append_utf8(b"source.cst", 0, b"Anna", b"first", 1, 1, 47)?;
    history.append_utf8(b"source.cst", 1, b"Anna", b"second", 1, 1, 49)?;
    let before = history.clone();
    let mut bank = RemakeBank { handle, language: None, stage: None };
    player.with_host(|host| {
        host.storage.backlogs.insert(handle, history);
        {
            let slice = crate::host_work_budget::Scope::enter(Duration::ZERO);
            assert!(!remake_backlog(host, &mut bank)?);
            assert!(slice.yielded());
        }
        assert_eq!(host.storage.backlogs[&handle], before);
        assert_eq!(bank.stage.as_ref().unwrap().rows.len(), 1);

        let mut saved = FesTextStore::default();
        let old: FesTextStore = decode_component(&encode_component(&saved)?)?;
        assert!(old.remakes.is_empty());
        saved.remakes.insert(1, PendingRemake {
            offset: 24, block: b"main".to_vec(), banks: VecDeque::new(), current: Some(bank.clone()),
        });
        let mut restored: FesTextStore = decode_component(&encode_component(&saved)?)?;
        let mut restored_bank = restored.remakes.remove(&1).unwrap().current.unwrap();
        assert_eq!(restored_bank.handle, handle);
        assert_eq!(restored_bank.language, None);
        assert!(restored_bank.stage.is_none());
        assert!(remake_backlog(host, &mut restored_bank)?);
        let remade = &host.storage.backlogs[&handle];
        assert_eq!(remade.lines().len(), before.lines().len());
        assert!(remade.lines().iter().zip(before.lines()).all(|(new, old)| {
            new.segment == old.segment && if old.segment == u32::MAX { new.text == old.text } else { new.text.is_empty() }
        }));
        assert_eq!(remade.segments().iter().map(|s| s.extra).collect::<Vec<_>>(), [47, 49]);

        host.storage.backlogs.get_mut(&handle).unwrap().restore(&before.serialize()?)?;
        assert!(remake_backlog(host, &mut bank).is_err());
        assert!(bank.stage.is_none());
        assert_eq!(host.storage.backlogs[&handle].serialize()?, before.serialize()?);
        Ok(())
    })
}

#[test]
fn log_remake_keeps_declared_base_codec_and_bound_utf8_overrides() {
    use cs2_formats::CstlMessage;
    use cs2_script::CstRecord;

    let mut scene = Scene {
        document: Arc::new(CstDocument {
            records: vec![
                CstRecord { kind: 0x21, text: b"\xc2\xa9".to_vec() },
                CstRecord { kind: 0x20, text: b"\\r\xc2\xa9".to_vec() },
                CstRecord { kind: 0x20, text: b"\\r!".to_vec() },
            ],
            inputs: std::iter::once(0..3).collect(),
        }),
        localization: Some(Arc::new(CstlTable {
            languages: vec!["bound".into()],
            messages: vec![vec![CstlMessage { name: String::new(), content: "\u{65e5}\u{1f}".into() }]],
        })),
        encoding: ScriptTextEncoding::Cp932,
    };
    for (codec, expected) in [
        (ScriptTextEncoding::Cp932, "\u{ff82}\u{ff69}"),
        (ScriptTextEncoding::Gbk, "\u{6f0f}"),
        (ScriptTextEncoding::Utf8, "\u{a9}"),
    ] {
        scene.encoding = codec;
        assert_eq!(read_input(&scene, 0, "unbound").unwrap(),
            (format!("{expected}!").into_bytes(), Some(expected.as_bytes().to_vec())));
        assert_eq!(read_input(&scene, 0, "bound").unwrap(),
            ("\u{65e5}".as_bytes().to_vec(), Some(Vec::new())));
    }
    Arc::make_mut(&mut scene.document).records[1].text = b"\x81".to_vec();
    assert_eq!(read_input(&scene, 0, "unbound").unwrap().0, "\u{fffd}!".as_bytes());

    let table = Arc::make_mut(scene.localization.as_mut().unwrap());
    table.messages[0][0].name = "A\0B".into();
    table.messages[0][0].content = "\u{65e5}".repeat(800);
    let mut warnings = Vec::new();
    let (row, name) = read_input_with_recovery(&scene, 0, "bound", |record, codec, offset| {
        warnings.push((record, codec, offset));
    }).unwrap();
    let row = std::str::from_utf8(&row).unwrap();
    assert_eq!(name.unwrap(), "A\u{fffd}B".as_bytes());
    assert_eq!(row, format!("{}\u{fffd}", "\u{65e5}".repeat(681)));
    assert_eq!(warnings, [(0, ScriptTextEncoding::Utf8, 1), (1, ScriptTextEncoding::Utf8, 2043)]);
}

#[test]
#[ignore = "requires the installed Grisaia Eden game and an isolated profile"]
fn grisaia_eden_mixed_archive_text_backlog_and_cst_reopen() -> Result<()> {
    use crate::particle_plugin_digest::sha256;
    use cs2_runtime::object_graph::{decode_component, encode_component};
    use cs2_script::{Host, NativeReturn, Vm};

    let root = std::env::var_os("CS2_EDEN_TEXT_TEST_ROOT").context("installed game root required")?;
    let profile = std::path::PathBuf::from(std::env::var_os("CS2_EDEN_TEXT_TEST_PROFILE")
        .context("isolated profile required")?);
    std::fs::create_dir_all(&profile).context("create isolated CST checkpoint directory")?;
    let mut player = crate::HeadlessPlayer::open_with_save_root(&root, &profile)?;
    let mut vm = Vm::new();
    vm.bind_external(vec![0; 4096])?;
    let scene_name = 0x8000_0100;
    let output = 0x8000_0400;
    let args = |words: &[u32]| words.iter().flat_map(|word| word.to_le_bytes()).collect::<Vec<_>>();
    let body_hash = "69d0b63f3c4b50667d993303eb8e5772e087455965f97a81f6fea41c8d34ac72";
    let speaker_hash = "3398206e602e12d0af463cd54c3b90086cc6762e60a56aadba859012c37f78c6";
    let handle = player.with_host(|host| {
        let NativeReturn::Value(handle) = host.call(323, &[], &mut vm)? else {
            bail!("no CST context handle");
        };
        let japanese = load_scene(host, b"bla018G_A.cst")?;
        assert_eq!(japanese.encoding, ScriptTextEncoding::Cp932);
        let (row, _) = read_input(&japanese, 0, "unbound")?;
        assert_eq!(sha256(&row), "34bb1de6f71e0f4b6cb596b22768d8d5ff95cbf5a19714b69d74d7f95d694516");

        vm.write(scene_name, b"aft_002.cst\0")?;
        assert_eq!(host.call(325, &args(&[handle, scene_name]), &mut vm)?, NativeReturn::Value(1));
        host.read_cst_record(327, &args(&[handle, output, 0, 48]), &mut vm)?;
        host.call(276, &args(&[1000, output]), &mut vm)?;
        let raw = vm.read_string(output)?;
        let origin = host.data_services.cst_text_origins.shared(1000, &raw);
        assert_eq!(origin, Some(ScriptTextEncoding::Gbk));
        let decoded = super::decode_sourced_text(b"$str1000", &raw, ScriptTextEncoding::Cp932,
            ScriptTextEncoding::Cp932, false, |_| (&raw, origin))?.context("missing FES text")?;
        assert_eq!(sha256(decoded.as_bytes()), body_hash);

        let chinese = load_scene(host, b"aft_002.cst")?;
        let (row, speaker) = read_input(&chinese, 0, "unbound")?;
        assert_eq!(sha256(&row), body_hash);
        assert_eq!(sha256(&speaker.context("missing history speaker")?), speaker_hash);
        Ok(handle)
    })?;

    let checkpoint = profile.join("cst-checkpoint.bin");
    std::fs::write(&checkpoint, encode_component(&player.cst_context_snapshots()?)?)
        .context("write isolated CST checkpoint")?;
    drop(player);
    let mut reopened = crate::HeadlessPlayer::open_with_save_root(&root, &profile)?;
    let snapshot = decode_component(&std::fs::read(checkpoint).context("read isolated CST checkpoint")?)?;
    reopened.commit_cst_context_restore(crate::HeadlessPlayer::prepare_cst_context_restore(&snapshot)?);
    reopened.with_host(|host| {
        host.read_cst_record(1037, &args(&[handle, output, 0, 47]), &mut vm)?;
        assert_eq!(sha256(&vm.read_string(output)?), speaker_hash);
        host.read_cst_record(1037, &args(&[handle, output, 0, 48]), &mut vm)?;
        assert_eq!(sha256(&vm.read_string(output)?), body_hash);
        Ok(())
    })
}
