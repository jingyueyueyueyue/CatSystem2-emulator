//! Host budgets for reusable resources. Resource handles and suspended demand
//! requests keep their own ownership when a cache discards its copy.
use super::HeadlessPlayer;

const MIB: u64 = 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Pressure {
    Normal,
    Light,
    Severe,
}

#[derive(Clone, Copy)]
pub(super) struct ResourceCachePolicy {
    bytes: usize,
    normal_emote_budget: usize,
    pressure: Pressure,
}

impl ResourceCachePolicy {
    fn new(available: u64, normal_emote_budget: usize) -> Self {
        let bytes = if available == 0 { 64 * MIB }
            else { (available / 6).clamp(32 * MIB, 768 * MIB) };
        Self { bytes: bytes as usize, normal_emote_budget, pressure: Pressure::Normal }
    }

    // Fixed shares sum to 32. Each receiving cache also applies its own
    // maximum, so a small cache cannot overcommit another cache's share.
    fn unit(self) -> usize {
        let divisor = match self.pressure {
            Pressure::Normal => 1,
            Pressure::Light => 2,
            Pressure::Severe => 4,
        };
        self.bytes / (32 * divisor)
    }

    fn emote_budget(self) -> usize {
        let shared = 3 * self.unit();
        if self.pressure == Pressure::Normal {
            shared.max(self.normal_emote_budget)
        } else {
            shared
        }
    }

    pub(super) fn gallery_budget(self) -> usize {
        self.unit()
    }
}

impl HeadlessPlayer {
    pub(super) fn configure_resource_cache_budgets(&mut self, available: u64, normal_emote_budget: usize) {
        let policy = ResourceCachePolicy::new(available, normal_emote_budget);
        self.data_services.resource_cache_policy = Some(policy);
        self.apply_resource_cache_budgets(policy);
    }

    /// Reduce admission to reusable caches after a host memory-pressure event.
    /// Severe pressure also suspends read-ahead and speculative image/model preparation.
    pub fn trim_resource_caches(&mut self, severe: bool) {
        let policy = self.data_services.resource_cache_policy
            .get_or_insert_with(|| ResourceCachePolicy::new(0, 0));
        let next = if severe { Pressure::Severe } else { Pressure::Light };
        policy.pressure = policy.pressure.max(next);
        let policy = *policy;
        self.apply_resource_cache_budgets(policy);
    }

    /// Restore normal cache admission after the host returns to the foreground.
    pub fn restore_resource_cache_budgets(&mut self) {
        if let Some(policy) = &mut self.data_services.resource_cache_policy
            && policy.pressure != Pressure::Normal
        {
            policy.pressure = Pressure::Normal;
            let policy = *policy;
            self.apply_resource_cache_budgets(policy);
        }
    }

    fn apply_resource_cache_budgets(&mut self, policy: ResourceCachePolicy) {
        let unit = policy.unit();
        let speculative = if policy.pressure == Pressure::Severe { 0 } else { unit };
        let data = &mut self.data_services;
        data.image_manager.set_host_cache_limit(4 * unit);
        data.ordinary.set_preload_budgets(3 * unit, 2 * unit, 2 * speculative, 3 * speculative, 3 * speculative);
        data.emote.set_model_cache_budget(policy.emote_budget());
        data.fes_save_cache.set_host_budget(unit);
        data.tasks.fes.platform.set_gallery_cache_budget(policy.gallery_budget());
        data.message_device.set_glyph_cache_budget(unit);
        if policy.pressure != Pressure::Normal {
            data.tasks.render.trim_work_canvases();
        }
        if policy.pressure == Pressure::Severe {
            self.scene_compositor.trim_reusable_frames();
            if let Some(jobs) = &self.scene_render_jobs { jobs.trim_reusable_frames(); }
            data.prefetch_scratch = Default::default();
        }
        super::fes_image_cache::set_cache_budget(unit);
        #[cfg(target_os = "android")]
        {
            super::audio_decode::set_cache_budget(3 * unit);
            super::image_manager::set_material_pool_budget(unit * 32);
        }
        #[cfg(all(feature = "gpu-raster", target_os = "android"))]
        super::gpu_raster::set_host_cache_budget(&self.gpu_context, 5 * unit, policy.pressure == Pressure::Severe);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_emote_budget_is_preserved_until_memory_pressure_trims_it() {
        let mut policy = ResourceCachePolicy::new(8 * 1024 * MIB, (1024 * MIB) as usize);
        assert_eq!(policy.emote_budget(), (1024 * MIB) as usize);
        policy.pressure = Pressure::Light;
        assert_eq!(policy.emote_budget(), 3 * policy.unit());
        assert!(policy.emote_budget() < (1024 * MIB) as usize);
        policy.pressure = Pressure::Severe;
        assert_eq!(policy.emote_budget(), 3 * policy.unit());
        policy.pressure = Pressure::Normal;
        assert_eq!(policy.emote_budget(), (1024 * MIB) as usize);
    }

    #[test]
    fn zero_normal_emote_budget_falls_back_to_shared_slice() {
        let policy = ResourceCachePolicy::new(0, 0);
        assert_eq!(policy.emote_budget(), 3 * policy.unit());
        assert_eq!(policy.emote_budget(), (6 * MIB) as usize);
    }
}
