//! Content identities used to select recovered executable and script ABIs.
use std::{cell::RefCell, collections::VecDeque, sync::{Arc, Weak}};

use cs2_runtime::{ResourceCandidate, ResourceIndex, RuntimeError, RuntimeResult,
    engine_identity_quirks::ReviewedEngine, resource_router::ResourceMode};

use super::{LoggingHost, resource_preload::ResourceStamp};

#[derive(Default)]
pub(super) struct CompatibilityDigests {
    entries: RefCell<VecDeque<Entry>>,
    fes_programs: RefCell<VecDeque<VerifiedFesProgram>>,
}

struct Entry {
    stamp: ResourceStamp,
    bytes: usize,
    digest: Arc<str>,
}

struct VerifiedFesProgram {
    stamp: ResourceStamp,
    size: usize,
    expected_digest: &'static str,
    program: Weak<cs2_script::FesProgram>,
    matches: bool,
}

impl CompatibilityDigests {
    pub(super) fn rebellions_executable(&self, resources: &ResourceIndex) -> Option<Arc<str>> {
        const SIZE: usize = 4_350_976;
        let candidate = resources.resolve_plain_file("REBELLIONS.exe").ok().flatten()
            .filter(|candidate| candidate.size == SIZE as u64)?;
        self.bounded_candidate(resources, candidate, SIZE).ok().flatten()
    }

    pub(super) fn matches_rebellions_executable(&self, resources: &ResourceIndex) -> bool {
        self.rebellions_executable(resources)
            .is_some_and(|digest| ReviewedEngine::Rebellions.matches_sha256(digest))
    }

    pub(super) fn candidate(
        &self, resources: &ResourceIndex, candidate: &ResourceCandidate,
    ) -> RuntimeResult<Arc<str>> {
        self.get(candidate, usize::MAX, || resources.read_candidate(candidate).map(Some))?
            .ok_or_else(|| RuntimeError::Archive("resource identity exceeds its read limit".into()))
    }

    pub(super) fn category(
        &self, resources: &ResourceIndex, category: &[u8], name: &str,
    ) -> RuntimeResult<Option<Arc<str>>> {
        for name in resources.category_names(category, name)? {
            if let Some(candidate) = resources.resolve_mode_candidate(&name, ResourceMode::LooseFirst)? {
                return self.candidate(resources, candidate).map(Some);
            }
        }
        Ok(None)
    }

    pub(super) fn bounded_candidate(
        &self, resources: &ResourceIndex, candidate: &ResourceCandidate, limit: usize,
    ) -> RuntimeResult<Option<Arc<str>>> {
        if candidate.size > limit as u64 {
            return Ok(None);
        }
        self.get(candidate, limit, || resources.read_candidate_bounded(candidate, limit))
    }

    fn get(
        &self, candidate: &ResourceCandidate, limit: usize,
        read: impl FnOnce() -> RuntimeResult<Option<Vec<u8>>>,
    ) -> RuntimeResult<Option<Arc<str>>> {
        const MAX_ENTRIES: usize = 32;
        let stamp = ResourceStamp::observe(candidate);
        if let Some(stamp) = &stamp {
            let mut entries = self.entries.borrow_mut();
            if let Some(index) = entries.iter().position(|prior| prior.stamp == *stamp)
                && let Some(entry) = entries.remove(index)
            {
                let digest = (entry.bytes <= limit).then(|| entry.digest.clone());
                entries.push_back(entry);
                return Ok(digest);
            }
        }
        let Some(bytes) = read()? else { return Ok(None); };
        let digest: Arc<str> = cs2_script::sha256(&bytes).into();
        if let Some(stamp) = stamp
            && ResourceStamp::observe(candidate).as_ref() == Some(&stamp)
        {
            let mut entries = self.entries.borrow_mut();
            if entries.len() == MAX_ENTRIES {
                entries.pop_front();
            }
            entries.push_back(Entry { stamp, bytes: bytes.len(), digest: digest.clone() });
        }
        Ok(Some(digest))
    }
}

impl LoggingHost<'_> {
    pub(super) fn matches_rebellions_executable(&self) -> bool {
        self.data_services.compatibility_digests.matches_rebellions_executable(self.resources)
    }

    pub(super) fn matches_fes_program(
        &self, member: &str, size: usize, digest: &'static str, program: &Arc<cs2_script::FesProgram>,
    ) -> bool {
        let Ok(names) = self.resources.category_names(b"fes", member) else { return false; };
        let Some(candidate) = names.iter().find_map(|name| self.resources.find(name)) else { return false; };
        let stamp = ResourceStamp::observe(candidate);
        let cache = &self.data_services.compatibility_digests.fes_programs;
        if let Some(stamp) = &stamp
            && let Some(entry) = cache.borrow().iter().find(|entry| {
                entry.stamp == *stamp && entry.size == size && entry.expected_digest == digest
                    && std::ptr::eq(entry.program.as_ptr(), Arc::as_ptr(program))
            })
        {
            return entry.matches;
        }
        let Ok(Some(bytes)) = self.resources.read_candidate_bounded(candidate, size) else { return false; };
        let matches = bytes.len() == size && cs2_script::sha256(&bytes) == digest
            && cs2_script::FesProgram::parse(&bytes).is_ok_and(|parsed| &parsed == program.as_ref());
        if let Some(stamp) = stamp && ResourceStamp::observe(candidate).as_ref() == Some(&stamp) {
            let mut cache = cache.borrow_mut();
            if cache.len() == 8 { cache.pop_front(); }
            cache.push_back(VerifiedFesProgram {
                stamp, size, expected_digest: digest, program: Arc::downgrade(program), matches,
            });
        }
        matches
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compatibility_identity_reuses_only_the_observed_file_version() -> anyhow::Result<()> {
        let root = super::super::tests::TempDir::new();
        let file = root.0.join("companion.exe");
        std::fs::write(&file, b"original")?;
        let candidate = ResourceCandidate { name: "companion.exe".into(), size: 8, priority: 0,
            location: cs2_runtime::ResourceLocation::File { path: file.clone() } };
        let digests = CompatibilityDigests::default();
        let read = || Ok(Some(std::fs::read(&file).map_err(|source| RuntimeError::Io { path: file.clone(), source })?));
        let first = digests.get(&candidate, 8, read)?.unwrap();
        let cached = digests.get(&candidate, 8, || panic!("compatible file was reread"))?.unwrap();
        assert!(Arc::ptr_eq(&first, &cached));
        assert!(digests.get(&candidate, 7, || panic!("cached length exceeds the limit"))?.is_none());

        std::fs::write(&file, b"replacement")?;
        let second = digests.get(&candidate, usize::MAX, read)?.unwrap();
        assert_ne!(first, second);
        assert_eq!(second.as_ref(), cs2_script::sha256(b"replacement"));
        Ok(())
    }
}
