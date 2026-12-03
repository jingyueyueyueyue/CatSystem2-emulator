//! Explicit compatibility data is bounded and tied to the selected game bytes.
use super::*;

impl HeadlessPlayer {
    pub(super) fn load_declared_compatibility(&mut self) -> Result<()> {
        use cs2_runtime::engine_profile::DeclaredQuirks;
        use std::io::Read;
        let path = self.root.path.join(DeclaredQuirks::FILE_NAME);
        let file = match fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error).context("open declared compatibility data"),
        };
        let mut bytes = Vec::new();
        file.take(DeclaredQuirks::MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
        anyhow::ensure!(bytes.len() <= DeclaredQuirks::MAX_BYTES, "compatibility data exceeds 64 KiB");
        // Hash the full selected script after normal resource routing. A loose
        // replacement therefore cannot inherit the original archive identity.
        let script = self.scan.resources.read("sscript.kcs").ok();
        let script_sha = script.as_ref().map(|bytes| particle_plugin_digest::sha256(bytes));
        let declared = DeclaredQuirks::from_json(&bytes,
            self.scan.engine.primary_executable.as_ref().map(|binary| binary.sha256.as_str()),
            script_sha.as_deref()).map_err(anyhow::Error::msg)?;
        self.log.push(format!("compatibility_manifest id={} source={}",
            declared.provenance().id, declared.provenance().source));
        self.data_services.declared_quirks = Some(declared);
        Ok(())
    }
}
