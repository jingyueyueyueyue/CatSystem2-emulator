//! Gallery banks use the ordinary static material worker and commit their
//! frames through the same image manager as synchronous loads.
use super::{ImageManager, LoggingHost, RgbaFrame, managed_plan_frame_names, material_async};
use cs2_runtime::ResourceIndex;
use std::{sync::Arc, task::Poll, vec::IntoIter};

// Each bank has its own transient worker queue. This slot only identifies its
// current category candidate and cannot collide with a suspended KCS call.
const CANDIDATE_SLOT: u32 = 0;

pub(crate) struct GalleryImageLoad {
    pub(crate) plan: String,
    names: IntoIter<String>,
    candidate: Option<String>,
    loads: material_async::Loads,
    projection_frame: Option<u32>,
}

impl GalleryImageLoad {
    pub(crate) fn new(resources: &ResourceIndex, plan: &str) -> anyhow::Result<Self> {
        Ok(Self {
            plan: plan.to_owned(),
            names: resources.category_names(b"image", plan)?.into_iter(),
            candidate: None,
            loads: Default::default(),
            projection_frame: None,
        })
    }

    pub(crate) fn projection(names: Vec<String>, frame: u32) -> Self {
        Self { plan: String::new(), names: names.into_iter(), candidate: None,
            loads: Default::default(), projection_frame: Some(frame) }
    }
}

impl LoggingHost<'_> {
    pub(crate) fn async_gallery_images(&self) -> bool {
        self.data_services.image_manager.async_enabled
    }

    pub(crate) fn poll_gallery_image(
        &mut self, load: &mut GalleryImageLoad,
    ) -> anyhow::Result<Poll<Option<RgbaFrame>>> {
        loop {
            if let Some(name) = &load.candidate {
                let resources = self.data_services.sound_async.resources
                    .get_or_insert_with(|| Arc::new(self.resources.clone())).clone();
                let prepared = match load.loads.poll(CANDIDATE_SLOT, resources) {
                    Ok(Some(mut ready)) => {
                        // An explicit preload may have become live while the
                        // worker was reading. The normal lookup still wins.
                        ready.prefer_live_preloads(|name|
                            self.data_services.ordinary.cached_resource_with_source(name).is_some());
                        Some(ready)
                    }
                    Ok(None) => return Ok(Poll::Pending),
                    // Stale work, capacity errors and worker timeouts can
                    // have a different result through the live resource index.
                    Err(_) => None,
                };
                let previous = self.data_services.image_manager.prepared_material.take();
                self.data_services.image_manager.prepared_material = prepared;
                let image = self.load_gallery_candidate(name, load.projection_frame);
                self.data_services.image_manager.prepared_material = previous;
                load.candidate = None;
                if let Some(image) = image? {
                    return Ok(Poll::Ready(Some(image)));
                }
            }

            let Some(name) = load.names.next() else { return Ok(Poll::Ready(None)); };
            let parts = match load.projection_frame {
                Some(frame) => vec![(name.clone(), frame)],
                None => managed_plan_frame_names(&name, 0)?,
            };
            let manager = &self.data_services.image_manager;
            let cached = parts.iter().filter(|(name, id)| {
                manager.geometry(name, *id).is_some()
                    || self.data_services.ordinary.cached_resource_with_source(name).is_some()
            }).map(|(name, id)| ImageManager::key(name, *id)).collect::<std::collections::BTreeSet<_>>();
            if parts.iter().all(|(name, id)| cached.contains(&ImageManager::key(name, *id))) {
                if let Some(image) = self.load_gallery_candidate(&name, load.projection_frame)? {
                    return Ok(Poll::Ready(Some(image)));
                }
                continue;
            }
            let ordinary = &self.data_services.ordinary;
            if let Some(frame) = load.projection_frame {
                load.loads.begin_projection(CANDIDATE_SLOT, name.clone(), frame,
                    ordinary.image_predecode_snapshot(), ordinary.image_ahead_snapshot())?;
            } else {
                load.loads.begin(CANDIDATE_SLOT, material_async::Operation::Wrapper, name.clone(),
                    self.storage.save_root.to_owned(), None, manager.initialized, cached,
                    ordinary.image_predecode_snapshot(), ordinary.image_ahead_snapshot())?;
            }
            load.candidate = Some(name);
        }
    }

    fn load_gallery_candidate(&mut self, name: &str, frame: Option<u32>) -> cs2_script::Result<Option<RgbaFrame>> {
        if let Some(frame) = frame { self.load_managed_image_projection(name, frame) }
        else { self.load_managed_image_plan(name, false) }
    }
}
