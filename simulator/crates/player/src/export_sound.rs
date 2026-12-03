//! Type46 post-export sound-scheme installation, with retained decisions and
//! per-registry-write cursors. No platform operation occurs during construction.
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;

use anyhow::{Context, Result, bail};
use cs2_runtime::ResourceIndex;
use cs2_runtime::export_sound::{ExportSoundEncoding, ExportSoundFile, ExportSoundScheme};
use cs2_runtime::compatibility_policy::{CompatibilityAction, CompatibilityDiagnostic, CompatibilityMode, OptionalOperation};

use crate::ScriptTextEncoding;

#[path = "export_sound_windows.rs"]
mod platform;
#[path = "export_sound_private.rs"]
mod private;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SoundQuestion {
    Register,
    Activate,
}

pub(crate) type SoundPrompt = fn(SoundQuestion) -> Result<bool>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RegistryMode {
    /// Exported files remain usable when the original system registry ABI is
    /// unknown. This state never authorizes a guessed A/W registry operation.
    Unavailable,
    Narrow,
    // This PE passes lstrlenW+1 directly as RegSetValueExW's byte count.
    // Keep that receiver behavior rather than silently repairing its data.
    WideCharacterCount,
}

pub(super) struct RegistryOperation {
    pub(super) key: String,
    pub(super) value: String,
    pub(super) create: bool,
}

#[derive(Clone)]
pub(super) struct PreparedScheme {
    pub(super) theme: String,
    events: Vec<(String, Option<String>)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Unavailable,
    Definition,
    AskRegister,
    Register,
    AskActivate,
    Activate,
    Registered,
    Activated,
    Done,
}

pub(super) struct SoundInstallation {
    definition: Vec<u8>,
    phase: Phase,
    scheme: Option<PreparedScheme>,
    plan: Option<Vec<RegistryOperation>>,
    cursor: usize,
    mode: RegistryMode,
    registered: bool,
    activated: bool,
    destination: PathBuf,
    ui: Option<JoinHandle<Result<bool>>>,
    ui_error: Option<String>,
    discovery: Option<JoinHandle<Result<Vec<RegistryOperation>>>>,
    private_root: PathBuf,
    diagnostics: Vec<CompatibilityDiagnostic>,
}

impl SoundInstallation {
    pub(super) fn new(
        definition: &[u8],
        destination: &Path,
        mode: RegistryMode,
        private_root: &Path,
    ) -> Self {
        let phase = if mode == RegistryMode::Unavailable {
            Phase::Unavailable
        } else {
            Phase::AskRegister
        };
        Self {
            definition: definition.to_vec(),
            phase,
            scheme: None,
            plan: None,
            cursor: 0,
            mode,
            registered: false,
            activated: false,
            destination: destination.to_owned(),
            ui: None,
            ui_error: None,
            discovery: None,
            private_root: private_root.to_owned(),
            diagnostics: Vec::new(),
        }
    }

    pub(super) fn state(&self) -> (bool, bool) {
        (self.registered, self.activated)
    }

    pub(super) fn take_diagnostics(&mut self) -> Vec<CompatibilityDiagnostic> {
        std::mem::take(&mut self.diagnostics)
    }

    fn optional_failure(&mut self, mode: CompatibilityMode, operation: OptionalOperation, detail: String) -> Result<()> {
        let diagnostic = mode.optional_failure(operation, detail);
        let reject = diagnostic.action == CompatibilityAction::Reject;
        let error = reject.then(|| diagnostic.detail.clone());
        self.diagnostics.push(diagnostic);
        if let Some(error) = error { bail!("{error}"); }
        Ok(())
    }

    /// Destruction waits for its already visible dialog without blocking the
    /// scheduler or applying an unanswered registration after task deletion.
    pub(super) fn can_release(&self) -> bool {
        self.ui.as_ref().is_none_or(JoinHandle::is_finished)
            && self.discovery.as_ref().is_none_or(JoinHandle::is_finished)
    }

    fn poll_ui(&mut self, action: UiAction, prompt: Option<SoundPrompt>) -> Result<Option<bool>> {
        // Android installs a private application theme and has no system-wide
        // sound-scheme consent prompt. An installed app UI adapter can opt out.
        #[cfg(target_os = "android")]
        if matches!(action, UiAction::Notice(_)) || prompt.is_none() {
            return Ok(Some(true));
        }
        if let Some(error) = &self.ui_error {
            bail!("{error}");
        }
        if self.ui.is_none() {
            self.ui = Some(
                std::thread::Builder::new()
                    .name("cs2-export-sound-ui".into())
                    .spawn(move || match action {
                        UiAction::Question(question) => {
                            prompt.unwrap_or(platform::confirm)(question)
                        }
                        UiAction::Notice(activated) => platform::notify(activated).map(|_| true),
                    })
                    .context("start sound-set dialog worker")?,
            );
            return Ok(None);
        }
        if !self.ui.as_ref().unwrap().is_finished() {
            return Ok(None);
        }
        let result = self
            .ui
            .take()
            .unwrap()
            .join()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("sound-set dialog worker panicked")));
        match result {
            Ok(answer) => Ok(Some(answer)),
            Err(error) => {
                self.ui_error = Some(format!("sound-set dialog: {error:#}"));
                bail!("{}", self.ui_error.as_deref().unwrap());
            }
        }
    }

    pub(super) fn advance(
        &mut self,
        resources: &ResourceIndex,
        encoding: ScriptTextEncoding,
        prompt: Option<SoundPrompt>,
        budget: usize,
        compatibility: CompatibilityMode,
    ) -> Result<bool> {
        for _ in 0..budget.min(64) {
            match self.phase {
                Phase::Unavailable => {
                    self.optional_failure(compatibility, OptionalOperation::ExportSoundSchemeRegistration,
                        "sound-export registry ABI needs an identified receiver; files were exported; registered=false activated=false".into())?;
                    self.phase = Phase::Done;
                }
                Phase::Definition => {
                    let name = encoding.decode(&self.definition).replace('\\', "/");
                    let bytes = resources
                        .read_category(b"export", &name)
                        .context("resolve and read sound-set definition resource")?;
                    let definition = ExportSoundScheme::decode(&bytes)?;
                    self.scheme = Some(prepare(&definition, encoding, &self.destination)?);
                    self.phase = Phase::Register;
                }
                Phase::AskRegister => {
                    let Some(yes) =
                        self.poll_ui(UiAction::Question(SoundQuestion::Register), prompt)?
                    else {
                        return Ok(false);
                    };
                    self.phase = if yes { Phase::Definition } else { Phase::Done };
                }
                Phase::Register | Phase::Activate => {
                    let scheme = self
                        .scheme
                        .as_ref()
                        .context("sound scheme was not prepared")?;
                    #[cfg(target_os = "android")]
                    {
                        if self.phase == Phase::Register {
                            private::register(&self.private_root, scheme)?;
                            self.registered = true;
                            self.phase = Phase::AskActivate;
                        } else {
                            private::select(&self.private_root, &scheme.theme)?;
                            self.activated = true;
                            self.phase = Phase::Activated;
                        }
                        continue;
                    }
                    #[cfg(not(target_os = "android"))]
                    {
                        if self.plan.is_none() {
                            if self.discovery.is_none() {
                                let scheme = scheme.clone();
                                let mode = self.mode;
                                let register = self.phase == Phase::Register;
                                self.discovery = Some(
                                    std::thread::Builder::new()
                                        .name("cs2-export-sound-registry".into())
                                        .spawn(move || {
                                            if register {
                                                platform::registration_plan(&scheme, mode)
                                            } else {
                                                platform::activation_plan(&scheme, mode)
                                            }
                                        })
                                        .context("start sound-set registry reader")?,
                                );
                                return Ok(false);
                            }
                            if !self.discovery.as_ref().unwrap().is_finished() {
                                return Ok(false);
                            }
                            self.plan =
                                Some(self.discovery.take().unwrap().join().unwrap_or_else(
                                    |_| Err(anyhow::anyhow!("sound-set registry reader panicked")),
                                )?);
                            self.cursor = 0;
                        }
                        let plan = self.plan.as_ref().unwrap();
                        if let Some(operation) = plan.get(self.cursor) {
                            platform::write(operation, self.mode)?;
                            self.cursor += 1;
                            continue;
                        }
                        self.plan = None;
                        self.cursor = 0;
                        if self.phase == Phase::Register {
                            self.registered = true;
                            self.phase = Phase::AskActivate;
                        } else {
                            self.activated = true;
                            self.phase = Phase::Activated;
                        }
                    }
                }
                Phase::AskActivate => {
                    let Some(yes) =
                        self.poll_ui(UiAction::Question(SoundQuestion::Activate), prompt)?
                    else {
                        return Ok(false);
                    };
                    self.phase = if yes {
                        Phase::Activate
                    } else {
                        Phase::Registered
                    };
                }
                Phase::Registered | Phase::Activated => {
                    match self.poll_ui(UiAction::Notice(self.phase == Phase::Activated), prompt) {
                        Ok(None) => return Ok(false),
                        Ok(Some(_)) => {},
                        Err(error) => self.optional_failure(compatibility,
                            OptionalOperation::ExportSoundCompletionNotice, format!("{error:#}"))?,
                    }
                    self.phase = Phase::Done;
                }
                Phase::Done => return Ok(true),
            }
        }
        Ok(self.phase == Phase::Done)
    }
}

impl crate::HeadlessPlayer {
    /// Android shell lifecycle/UI events use explicit event names from the
    /// imported definition. None means absent/muted, not a device success.
    pub fn play_application_sound_event(&mut self, event: &str) -> Result<Option<u64>> {
        private::play(&self.save_root, event, &mut self.audio_host)
    }

    pub fn application_sound_schemes(&self) -> Result<(Option<String>, Vec<String>)> {
        let library = private::load(&self.save_root)?;
        Ok((
            library.selected().map(str::to_owned),
            library.themes().map(str::to_owned).collect(),
        ))
    }

    pub fn select_application_sound_scheme(&mut self, theme: &str) -> Result<()> {
        private::select(&self.save_root, theme)
    }
}

#[derive(Clone, Copy)]
enum UiAction {
    Question(SoundQuestion),
    Notice(bool),
}

fn prepare(
    definition: &ExportSoundScheme,
    encoding: ScriptTextEncoding,
    destination: &Path,
) -> Result<PreparedScheme> {
    let encoding = match definition.encoding {
        ExportSoundEncoding::Script => encoding,
        ExportSoundEncoding::Cp932 => ScriptTextEncoding::Cp932,
        ExportSoundEncoding::Gbk => ScriptTextEncoding::Gbk,
        ExportSoundEncoding::Utf8 => ScriptTextEncoding::Utf8,
    };
    let theme = encoding.decode(&definition.theme);
    component(&theme)?;
    let mut events = Vec::new();
    for event in &definition.events {
        let name = encoding.decode(&event.name);
        component(&name)?;
        let file = match &event.file {
            ExportSoundFile::KeepCurrent => None,
            ExportSoundFile::Mute => Some(String::new()),
            ExportSoundFile::File(file) => {
                let file = encoding.decode(file);
                let path = super::export_path(destination, &file)?;
                // Registry sound filenames need an absolute path independent
                // of whichever working directory the user later launches.
                let path = std::path::absolute(path)?;
                Some(path.to_string_lossy().into_owned())
            }
        };
        events.push((name, file));
    }
    Ok(PreparedScheme { theme, events })
}

fn component(value: &str) -> Result<()> {
    if value.is_empty() || value.contains(['\\', '/', '\0']) || value.encode_utf16().count() >= 256
    {
        bail!("sound-set registry name is empty, too long or contains a separator");
    }
    Ok(())
}

pub(super) fn append_overrides(plan: &mut Vec<RegistryOperation>, scheme: &PreparedScheme) {
    for (event, file) in &scheme.events {
        if let Some(file) = file {
            plan.push(RegistryOperation {
                key: format!(
                    "AppEvents\\Schemes\\Apps\\.Default\\{event}\\{}",
                    scheme.theme
                ),
                value: file.clone(),
                create: false,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_registry_abi_finishes_without_prompt_or_definition_side_effects() {
        let temp = crate::tests::TempDir::new();
        let resources = ResourceIndex::scan(&temp.0).unwrap();
        let mut installation = SoundInstallation::new(
            b"missing-definition.xml",
            &temp.0.join("export"),
            RegistryMode::Unavailable,
            &temp.0,
        );
        let prompt: SoundPrompt = |_| panic!("unknown registry ABI must not ask to register");
        assert_eq!(installation.state(), (false, false));
        assert!(installation.can_release());
        assert!(installation.advance(&resources, ScriptTextEncoding::Cp932, Some(prompt), 1, CompatibilityMode::Tolerant).unwrap());
        assert!(installation.advance(&resources, ScriptTextEncoding::Cp932, Some(prompt), 0, CompatibilityMode::Tolerant).unwrap());
        assert_eq!(installation.state(), (false, false));
        let diagnostics = installation.take_diagnostics();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].action, CompatibilityAction::SkipOptional);
        assert_eq!(std::fs::read_dir(&temp.0).unwrap().count(), 0);
    }

    #[test]
    fn strict_unknown_registry_abi_preserves_unregistered_state_and_reports_error() {
        let temp = crate::tests::TempDir::new();
        let resources = ResourceIndex::scan(&temp.0).unwrap();
        let mut installation = SoundInstallation::new(b"missing", &temp.0, RegistryMode::Unavailable, &temp.0);
        assert!(installation.advance(&resources, ScriptTextEncoding::Cp932, None, 1, CompatibilityMode::Strict).is_err());
        assert_eq!(installation.state(), (false, false));
        assert_eq!(installation.take_diagnostics()[0].action, CompatibilityAction::Reject);
        assert!(installation.can_release());
        assert_eq!(std::fs::read_dir(&temp.0).unwrap().count(), 0);
    }

    #[test]
    #[cfg(not(target_os = "android"))]
    fn completion_notice_failure_preserves_real_registration_state_in_both_modes() {
        let temp = crate::tests::TempDir::new();
        let resources = ResourceIndex::scan(&temp.0).unwrap();
        for mode in [CompatibilityMode::Strict, CompatibilityMode::Tolerant] {
            let mut installation = SoundInstallation::new(b"missing", &temp.0, RegistryMode::Narrow, &temp.0);
            installation.phase = Phase::Registered;
            installation.registered = true;
            installation.ui_error = Some("synthetic completion notice failure".into());
            let result = installation.advance(&resources, ScriptTextEncoding::Cp932, None, 1, mode);
            assert_eq!(result.is_ok(), mode == CompatibilityMode::Tolerant);
            assert_eq!(installation.state(), (true, false));
            assert_eq!(installation.take_diagnostics()[0].operation, OptionalOperation::ExportSoundCompletionNotice);
        }
        assert_eq!(std::fs::read_dir(&temp.0).unwrap().count(), 0);
    }
}
