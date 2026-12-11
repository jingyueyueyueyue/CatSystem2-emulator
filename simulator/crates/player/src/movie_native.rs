//! Ordinary movie natives, independently implemented from docs/movie.md ABI.
//! The EX movie controls add pause, resume, and playback rate to the original ABI.
use cs2_runtime::engine_identity_quirks::ReviewedEngine;
use crate::{LoggingHost, expand_kcs_format, native_state_error, read_u32};
use cs2_runtime::{MovieHost, MovieLoadResult, MovieRequest, RuntimeError};
use cs2_script::{NativeReturn, Vm};

pub(super) struct PendingMovieControl {
    index: u32,
    arguments: Vec<u8>,
    resource: u32,
    playback: u64,
    operation: MovieControl,
}

enum MovieControl {
    Pause(crate::movie::MoviePauseTicket),
    Stop { was_playing: bool },
    Release,
    Load(MovieLoadControl),
    Start(MovieStartControl),
}

enum MovieLoadControl {
    Unload(Option<String>),
    Probe(crate::movie::MovieProbeTicket),
}

enum MovieStartControl {
    Probe { ticket: crate::movie::MovieProbeTicket, request: MovieRequest, count: u32 },
    Playback(crate::movie::MovieStartTicket),
}

impl LoggingHost<'_> {
    pub(super) fn decode_movie_name(&self, bytes: &[u8]) -> cs2_script::Result<String> {
        let bytes = crate::trim_nul(bytes);
        if bytes.len() >= 260 {
            return Err(native_state_error(
                "movie resource name exceeds 259 encoded bytes",
            ));
        }
        crate::sound_native::decode_name(self.execution.text_encoding, bytes)
            .map_err(|_| {
                native_state_error("movie resource name is invalid in the declared script encoding")
            })
    }

    pub(super) fn movie_resource_candidates(
        &mut self,
        category: &[u8],
        _prefix: &str,
        name: &str,
    ) -> cs2_script::Result<Vec<String>> {
        let names = self.resources.category_names(category, name)
            .map_err(|cause| record_host_error(self.observation.events, cause))?;
        for name in &names {
            let encoded =
                crate::sound_native::encode_name(self.execution.text_encoding, name).map_err(|_| {
                    native_state_error(
                        "completed movie resource name cannot use the declared script encoding",
                    )
                })?;
            if encoded.len() >= 260 {
                return Err(native_state_error(
                    "completed movie resource name exceeds 259 encoded bytes",
                ));
            }
        }
        Ok(names)
    }

    pub(super) fn movie_options_native(
        &mut self,
        index: u32,
        arguments: &[u8],
    ) -> cs2_script::Result<NativeReturn> {
        if index == 417 && arguments.len() == 4 {
            let requested = read_u32(arguments, 0)? as i32;
            if let Some(host) = self.media.movie_host.as_deref_mut()
                && host.loaded_has_audio() == Some(true)
            {
                host.set_volume(legacy_movie_gain(requested));
            }
            return Ok(NativeReturn::Continue);
        }
        let required = match index {
            417 | 997 => 8,
            788 => 20,
            998 => 4,
            _ => return Err(native_state_error("unknown movie option native")),
        };
        if arguments.len() != required {
            return Err(native_state_error(
                "movie option native argument byte count is invalid",
            ));
        }
        let handle = read_u32(arguments, 0)?;
        if handle == 0 {
            return Ok(if index == 998 {
                NativeReturn::Value(0)
            } else {
                NativeReturn::Continue
            });
        }
        if !self.media.movie_resources.contains_key(&handle) {
            return Err(native_state_error(
                "movie option handle is missing or has the wrong type",
            ));
        }
        let effective_volume = if index == 417 {
            self.ensure_legacy_sound_settings()?;
            let block = &self.storage.system_config_blocks[0];
            // Fixed baseline sound-block field offsets, independently read
            // from the settings field layout (not a copied implementation).
            let field = |offset: usize| -> cs2_script::Result<i32> {
                let bytes = block.get(offset..offset + 4).ok_or_else(|| {
                    native_state_error("legacy sound configuration block is truncated")
                })?;
                Ok(i32::from_le_bytes(bytes.try_into().unwrap()))
            };
            let requested = read_u32(arguments, 4)? as i32;
            if field(0x15e8)? != 0 || field(0x15ec)? != 0 {
                0
            } else {
                let background = field(0x15d8)?.wrapping_mul(field(0x15d4)?) / 100;
                requested.wrapping_mul(background) / 100
            }
        } else {
            100
        };
        let events = &mut *self.observation.events;
        let host = self
            .media.movie_host
            .as_deref_mut()
            .ok_or_else(|| native_state_error("movie options have no real movie host"))?;
        let host = host.movie_player_mut(handle);
        match index {
            417 => host.set_volume(effective_volume),
            788 => host
                .set_display_rectangle([
                    read_u32(arguments, 4)? as i32,
                    read_u32(arguments, 8)? as i32,
                    read_u32(arguments, 12)? as i32,
                    read_u32(arguments, 16)? as i32,
                ])
                .map_err(|cause| record_host_error(events, cause))?,
            997 => host.set_game_drawing(read_u32(arguments, 4)? != 0),
            998 => {
                return host
                    .duration_millis()
                    .map(NativeReturn::Value)
                    .map_err(|cause| record_host_error(events, cause));
            }
            _ => unreachable!(),
        }
        Ok(NativeReturn::Continue)
    }

    pub(super) fn load_movie_native(
        &mut self,
        arguments: &[u8],
        vm: &mut Vm,
    ) -> cs2_script::Result<NativeReturn> {
        if arguments.len() != 4 {
            return Err(native_state_error(
                "native 265 requires exactly one name-format address",
            ));
        }
        let owner = self.execution.current_task_id;
        let asynchronous = self.async_image_records();
        let mut pending = self.data_services.movie_controls.remove(&owner);
        if pending.as_ref().is_some_and(|pending| pending.index != 265 || pending.arguments != arguments) {
            if let Some(pending) = pending { self.data_services.movie_controls.insert(owner, pending); }
            return Err(native_state_error("movie load continuation changed its invocation"));
        }
        let new_resource = if pending.is_none() {
            if asynchronous && self.data_services.movie_controls.values().any(|pending| {
                matches!(pending.operation, MovieControl::Load(_))
                    || matches!(pending.operation, MovieControl::Release | MovieControl::Start(_))
                    && self.media.movie_host.as_deref().is_some_and(|host| !host.is_plane_movie(pending.resource))
            }) {
                return Ok(NativeReturn::Retry);
            }
            let source = vm.read_string(read_u32(arguments, 0)?)?;
            let expanded = expand_kcs_format(vm, &source, 0)?;
            let name = self.decode_movie_name(&expanded)?;
            self.movie_resource_candidates(b"movie", "movie", &name)?.into_iter().next()
        } else {
            None
        };
        let events = &mut *self.observation.events;
        let host = self
            .media.movie_host
            .as_deref_mut()
            .ok_or_else(|| native_state_error("native 265 has no real movie host"))?;
        let load = if let Some(PendingMovieControl { operation: MovieControl::Load(MovieLoadControl::Probe(ticket)), .. }) = &mut pending {
            match host.poll_load(ticket).map_err(|cause| record_host_error(events, cause))? {
                Some(load) => load,
                None => {
                    self.data_services.movie_controls.extend(pending.map(|pending| (owner, pending)));
                    return Ok(NativeReturn::Retry);
                }
            }
        } else {
            let resource = if let Some(pending) = pending {
                let MovieControl::Load(MovieLoadControl::Unload(resource)) = pending.operation else {
                    return Err(native_state_error("movie load continuation has an invalid phase"));
                };
                if !host.poll_unload() {
                    self.data_services.movie_controls.insert(owner, PendingMovieControl {
                        operation: MovieControl::Load(MovieLoadControl::Unload(resource)), ..pending
                    });
                    return Ok(NativeReturn::Retry);
                }
                resource
            } else {
                if asynchronous && host.begin_unload() {
                    self.data_services.movie_controls.insert(owner, PendingMovieControl {
                        index: 265, arguments: arguments.to_vec(), resource: 0, playback: 0,
                        operation: MovieControl::Load(MovieLoadControl::Unload(new_resource)),
                    });
                    return Ok(NativeReturn::Retry);
                }
                new_resource
            };
            host.unload().map_err(|cause| record_host_error(events, cause))?;
            self.media.movie_playbacks.retain(|handle, _| host.is_plane_movie(*handle));
            self.media.movie_resources.retain(|handle, _| host.is_plane_movie(*handle));

            let Some(resource) = resource.filter(|_| host.enabled()) else { return Ok(NativeReturn::Value(0)) };
            let request = MovieRequest { resource, looped: false, muted: false };
            if asynchronous {
                let mut ticket = host.begin_load(request);
                host.poll_load(&mut ticket).map_err(|cause| record_host_error(events, cause))?;
                self.data_services.movie_controls.insert(owner, PendingMovieControl {
                    index: 265, arguments: arguments.to_vec(), resource: 0, playback: 0,
                    operation: MovieControl::Load(MovieLoadControl::Probe(ticket)),
                });
                return Ok(NativeReturn::Retry);
            }
            host.load(request).map_err(|cause| record_host_error(events, cause))?
        };
        match load {
            MovieLoadResult::Missing | MovieLoadResult::Disabled => {
                return Ok(NativeReturn::Value(0));
            }
            MovieLoadResult::Ready(_) => {}
        }
        let (resource, _) = host.loaded_metadata()
            .ok_or_else(|| native_state_error("movie probe lost its loaded resource"))?;
        let resource = resource.to_owned();
        let handle = *self.storage.next_xml_handle;
        *self.storage.next_xml_handle = handle
            .checked_add(1)
            .ok_or_else(|| native_state_error("movie resource handle space exhausted"))?;
        if handle == 0 {
            return Err(native_state_error("movie resource handle zero is reserved"));
        }
        self.media.movie_resources.insert(handle, resource.clone());
        host.show_on_window();
        if let Some(event) = events.last_mut() {
            event.detail.push_str(&format!(
                " movie_load handle={handle} resource={resource:?}"
            ));
        }
        Ok(NativeReturn::Value(handle))
    }

    pub(super) fn control_movie_native(
        &mut self,
        index: u32,
        arguments: &[u8],
    ) -> cs2_script::Result<NativeReturn> {
        let implicit = arguments.is_empty() && (266..=270).contains(&index);
        let expected = if matches!(index, 266 | 1085) { 8 } else { 4 };
        if !implicit && arguments.len() != expected {
            return Err(native_state_error(match index {
                266 => "native 266 requires 0 or 8 argument bytes",
                1083 | 1084 => "native movie pause/resume requires one handle",
                1085 => "native movie rate requires a handle and percentage",
                _ => "native movie control requires 0 or 4 argument bytes",
            }));
        }
        let owner = self.execution.current_task_id;
        let async_controls = self.async_image_records();
        let mut ready_release = None;
        let mut ready_start = None;
        if let Some(mut pending) = self.data_services.movie_controls.remove(&owner) {
            if pending.index != index || pending.arguments != arguments {
                self.data_services.movie_controls.insert(owner, pending);
                return Err(native_state_error("movie control continuation changed its invocation"));
            }
            if !self.media.movie_resources.contains_key(&pending.resource) {
                return Ok(NativeReturn::Value(match pending.operation {
                    MovieControl::Pause(_) => 0,
                    MovieControl::Stop { was_playing } => u32::from(was_playing),
                    MovieControl::Release => 1,
                    MovieControl::Start(_) | MovieControl::Load(_) => 0,
                }));
            }
            let host = self.media.movie_host.as_deref_mut()
                .ok_or_else(|| native_state_error("movie control lost its movie host"))?
                .movie_player_mut(pending.resource);
            match &mut pending.operation {
                MovieControl::Release if host.poll_unload() => ready_release = Some(pending.resource),
                MovieControl::Start(start) => {
                    let events = &mut *self.observation.events;
                    match start {
                        MovieStartControl::Probe { ticket, request, count } => {
                            let probed = host.poll_load(ticket).map_err(|cause| record_host_error(events, cause))?;
                            if let Some(probed) = probed {
                                match probed {
                                    MovieLoadResult::Ready(_) => {}
                                    MovieLoadResult::Missing => return Err(record_host_error(events,
                                        RuntimeError::ResourceNotFound(request.resource.clone()))),
                                    MovieLoadResult::Disabled => return Err(record_host_error(events,
                                        crate::media_process::error("movie has no supported video dimensions"))),
                                }
                                *start = MovieStartControl::Playback(host.begin_play(request.clone(), *count)
                                    .map_err(|cause| record_host_error(events, cause))?);
                            }
                        }
                        MovieStartControl::Playback(ticket) => {
                            if let Some(started) = host.poll_play(ticket).map_err(|cause| record_host_error(events, cause))? {
                                ready_start = Some((pending.resource, started.handle));
                            }
                        }
                    }
                    if ready_start.is_none() {
                        self.data_services.movie_controls.insert(owner, pending);
                        return Ok(NativeReturn::Retry);
                    }
                }
                _ => {
                    let result = match &pending.operation {
                        MovieControl::Pause(ticket) => host.poll_pause(pending.playback, ticket),
                        MovieControl::Stop { was_playing } => host.finished(pending.playback)
                            .map(|finished| finished.then_some(*was_playing)),
                        MovieControl::Release | MovieControl::Start(_) | MovieControl::Load(_) => Ok(None),
                    }.map_err(|cause| record_host_error(self.observation.events, cause))?;
                    if let Some(value) = result {
                        return Ok(NativeReturn::Value(u32::from(value)));
                    }
                    self.data_services.movie_controls.insert(owner, pending);
                    return Ok(NativeReturn::Retry);
                }
            }
        }
        let handle = if let Some((handle, _)) = ready_start {
            handle
        } else if let Some(handle) = ready_release {
            handle
        } else if implicit {
            self.media.movie_host.as_deref().map_or(0, |host| {
                self.media.movie_resources
                    .keys()
                    .copied()
                    .find(|handle| !host.is_plane_movie(*handle))
                    .unwrap_or(0)
            })
        } else {
            read_u32(arguments, 0)?
        };
        if handle == 0 {
            return Ok(if index == 270 {
                NativeReturn::Continue
            } else {
                NativeReturn::Value(0)
            });
        }
        // Nonzero release succeeds even for an already released handle.
        if !self.media.movie_resources.contains_key(&handle) {
            return Ok(if index == 270 {
                NativeReturn::Continue
            } else {
                NativeReturn::Value(u32::from(index == 268))
            });
        }
        if self.media.movie_host.as_deref().is_some_and(|host| host.replacing_plane_movie(handle)) {
            return Ok(match index {
                268 => NativeReturn::Retry,
                270 => NativeReturn::Continue,
                _ => NativeReturn::Value(0),
            });
        }
        if self.data_services.movie_controls.values().any(|pending| {
            pending.resource == handle && matches!(pending.operation, MovieControl::Release | MovieControl::Start(_))
                || matches!(pending.operation, MovieControl::Load(_))
                    && self.media.movie_host.as_deref().is_some_and(|host| !host.is_plane_movie(handle))
        }) {
            return Ok(match index {
                268 => NativeReturn::Retry,
                270 => NativeReturn::Continue,
                _ => NativeReturn::Value(0),
            });
        }
        if matches!(index, 1083 | 1084) {
            let Some(playback) = self.media.movie_playbacks.get(&handle).copied() else {
                return Ok(NativeReturn::Value(0));
            };
            let host = self.media.movie_host.as_deref_mut()
                .ok_or_else(|| native_state_error("movie pause/resume has no real movie host"))?
                .movie_player_mut(handle);
            if async_controls {
                let events = &mut *self.observation.events;
                if host.finished(playback).map_err(|cause| record_host_error(events, cause))? {
                    return Ok(NativeReturn::Value(0));
                }
                let ticket = match host.begin_pause(playback, index == 1083) {
                    Ok(ticket) => ticket,
                    Err(_) if host.finished(playback).map_err(|cause| record_host_error(events, cause))? => {
                        return Ok(NativeReturn::Value(0));
                    }
                    Err(cause) => return Err(record_host_error(events, cause)),
                };
                self.data_services.movie_controls.insert(owner, PendingMovieControl {
                    index, arguments: arguments.to_vec(), resource: handle, playback,
                    operation: MovieControl::Pause(ticket),
                });
                return Ok(NativeReturn::Retry);
            }
            let changed = host.pause_active_playback(playback, index == 1083)
                .map_err(|cause| record_host_error(self.observation.events, cause))?;
            return Ok(NativeReturn::Value(u32::from(changed)));
        }
        if index == 1085 {
            let rate = read_u32(arguments, 4)?;
            let host = self.media.movie_host.as_deref_mut()
                .ok_or_else(|| native_state_error("movie rate has no real movie host"))?
                .movie_player_mut(handle);
            host.set_playback_rate(rate);
            return Ok(NativeReturn::Value(1));
        }
        let trace_daydream_end1 = self.data_services.story_trace
            && ReviewedEngine::Daydream.matches(self.css_task_sha())
            && self.media.movie_resources.get(&handle).is_some_and(|resource| {
                resource.rsplit(['/', '\\']).next().is_some_and(|member| member.eq_ignore_ascii_case("ed_c03.mpg"))
            });
        let trace_hatsumira_op = self.data_services.story_trace
            && ReviewedEngine::Hatsumira.matches(self.css_task_sha())
            && self.media.movie_resources.get(&handle).is_some_and(|resource|
                resource.eq_ignore_ascii_case("movie.int/hatsuop.mpg"));
        let trace_kanmi_op = self.data_services.story_trace
            && ReviewedEngine::KanmiPacked.matches(self.data_services.particle_message_pe_sha256)
            && self.media.movie_resources.get(&handle).is_some_and(|resource|
                resource.eq_ignore_ascii_case("movie.int/op.mpg"));
        let trace_neko = self.data_services.story_trace
            && ReviewedEngine::Nekopara.matches(self.css_task_sha());
        let neko_movie = self.media.movie_resources.get(&handle)
            .filter(|_| trace_neko)
            .and_then(|name| name.rsplit(['/', '\\']).next())
            .and_then(|name| match name.to_ascii_lowercase().as_str() {
                "nekopara3op.wmv" => Some("op"),
                "nekopara3ed.wmv" => Some("ed"),
                _ => None,
            });
        let trace_eden_op = index == 269 && self.data_services.story_trace
            && ReviewedEngine::GrisaiaEden.matches(self.css_task_sha())
            && self.media.movie_resources.get(&handle).map(String::as_str) == Some("movie.int/blaop1.mpg");
        let events = &mut *self.observation.events;
        let host = self
            .media.movie_host
            .as_deref_mut()
            .ok_or_else(|| native_state_error("movie control has no real movie host"))?;
        if index == 268 {
            if ready_release.is_none() && async_controls && host.movie_player_mut(handle).begin_unload() {
                self.data_services.movie_controls.insert(owner, PendingMovieControl {
                    index, arguments: arguments.to_vec(), resource: handle, playback: 0,
                    operation: MovieControl::Release,
                });
                return Ok(NativeReturn::Retry);
            }
            let playback = self.media.movie_playbacks.remove(&handle);
            let opening = self.data_services.story_trace && !host.is_plane_movie(handle)
                && self.media.movie_resources.get(&handle).is_some_and(|resource| {
                    resource.eq_ignore_ascii_case("movie.int/OPmovie.mpg")
                });
            // Diagnostic observations must not poll workers or consume another
            // movie plane's completion/error while this handle is released.
            let finished = playback.filter(|_| opening || trace_daydream_end1
                || trace_hatsumira_op && !host.is_plane_movie(handle))
                .is_some_and(|playback| host.replay_finished_naturally(playback));
            if let (Some(name), Some(playback)) = (neko_movie, playback) {
                let natural = host.replay_finished_naturally(playback);
                events.push(super::LogicEvent {
                    frame: self.observation.frame, kind: "neko-film-end".into(),
                    detail: format!("{name} handle={handle} playback={playback} natural={natural}"),
                });
            }
            if trace_kanmi_op && let Some(playback) = playback {
                let natural = host.replay_finished_naturally(playback);
                events.push(super::LogicEvent {
                    frame: self.observation.frame, kind: "kanmi-film-end".into(),
                    detail: format!("handle={handle} playback={playback} natural={natural}"),
                });
            }
            self.media.movie_resources.remove(&handle);
            if host.is_plane_movie(handle) {
                if let Some(movie) = host.planes.movies.get(&handle)
                    && let Some(node) = self.scene.scene_nodes.get_mut(&movie.target)
                {
                    node.initialized = false;
                    node.size = [0.; 2];
                }
                host.release_plane_handle(handle)
                    .map_err(|cause| record_host_error(events, cause))?;
            } else {
                host.unload()
                    .map_err(|cause| record_host_error(events, cause))?;
            }
            if finished && let Some(event) = events.last_mut() {
                if trace_daydream_end1 {
                    event.detail.push_str(&format!(" movie_daydream_end1_released handle={handle}"));
                } else if trace_hatsumira_op {
                    event.detail.push_str(&format!(" movie_hatsumira_op_released handle={handle}"));
                } else {
                    event.detail.push_str(&format!(" movie_naturally_released handle={handle}"));
                }
            }
            return Ok(NativeReturn::Value(1));
        }
        let host = host.movie_player_mut(handle);
        let playback = self.media.movie_playbacks.get(&handle).copied();
        match index {
            266 => {
                let count = if implicit { 1 } else { read_u32(arguments, 4)? };
                let started = if let Some((_, playback)) = ready_start {
                    playback
                } else {
                    if let Some(playback) = playback
                        && !host.finished(playback).map_err(|cause| record_host_error(events, cause))?
                    {
                        return Ok(NativeReturn::Value(0));
                    }
                    if let Some(playback) = self.media.movie_playbacks.remove(&handle) {
                        host.release(playback).map_err(|cause| record_host_error(events, cause))?;
                    }
                    let resource = self.media.movie_resources.get(&handle)
                        .ok_or_else(|| native_state_error("movie start lost its resource"))?.clone();
                    let request = MovieRequest { resource, looped: count == 0 || count == u32::MAX, muted: false };
                    if async_controls {
                        if !host.ready_for_start().map_err(|cause| record_host_error(events, cause))? {
                            return Ok(NativeReturn::Retry);
                        }
                        let start = if host.loaded_metadata().is_some_and(|(resource, _)| resource == request.resource) {
                            MovieStartControl::Playback(host.begin_play(request, count)
                                .map_err(|cause| record_host_error(events, cause))?)
                        } else {
                            let mut ticket = host.begin_load(request.clone());
                            host.poll_load(&mut ticket).map_err(|cause| record_host_error(events, cause))?;
                            MovieStartControl::Probe { ticket, request, count }
                        };
                        self.data_services.movie_controls.insert(owner, PendingMovieControl {
                            index, arguments: arguments.to_vec(), resource: handle, playback: 0,
                            operation: MovieControl::Start(start),
                        });
                        return Ok(NativeReturn::Retry);
                    }
                    host.play_count(request, count).map_err(|cause| record_host_error(events, cause))?.handle
                };
                self.media.movie_playbacks.insert(handle, started);
                if let Some(name) = neko_movie {
                    events.push(super::LogicEvent {
                        frame: self.observation.frame, kind: "neko-film-start".into(),
                        detail: format!("{name} handle={handle} playback={started} count={count}"),
                    });
                }
                if neko_movie == Some("ed") && let Some(value) = self.execution.shared_values.get(550) {
                    events.push(super::LogicEvent {
                        frame: self.observation.frame, kind: "neko-credits-flag".into(),
                        detail: format!("handle={handle} flag550={value}"),
                    });
                }
                if (trace_daydream_end1 || trace_hatsumira_op) && let Some(event) = events.last_mut() {
                    let operation = if trace_hatsumira_op { "hatsumira_op" } else { "daydream_end1" };
                    event.detail.push_str(&format!(" movie_{operation}_started handle={handle}"));
                }
                Ok(NativeReturn::Value(1))
            }
            267 => {
                let playing = if let Some(playback) = playback {
                    let playing = !host
                        .finished(playback)
                        .map_err(|cause| record_host_error(events, cause))?;
                    if playing && trace_daydream_end1 && let Some(event) = events.last_mut() {
                        event.detail.push_str(&format!(" movie_daydream_end1_interrupted handle={handle}"));
                    }
                    if playing || !implicit {
                        if async_controls && playing {
                            host.begin_stop_preserving_frame(playback)
                                .map_err(|cause| record_host_error(events, cause))?;
                            self.data_services.movie_controls.insert(owner, PendingMovieControl {
                                index, arguments: arguments.to_vec(), resource: handle, playback,
                                operation: MovieControl::Stop { was_playing: playing },
                            });
                            return Ok(NativeReturn::Retry);
                        }
                        host.stop(playback)
                            .map_err(|cause| record_host_error(events, cause))?;
                    }
                    playing
                } else {
                    false
                };
                Ok(NativeReturn::Value(u32::from(playing)))
            }
            269 => {
                let playing = if let Some(playback) = playback {
                    !host
                        .finished(playback)
                        .map_err(|cause| record_host_error(events, cause))?
                } else {
                    false
                };
                if trace_eden_op && !playing && let Some(playback) = playback
                    && host.replay_finished_naturally(playback)
                {
                    events.push(super::LogicEvent {
                        frame: self.observation.frame, kind: "story-op-finished".into(),
                        detail: format!("handle={handle} playback={playback}"),
                    });
                }
                Ok(NativeReturn::Value(u32::from(playing)))
            }
            270 => {
                // The formal window event loop consumes this exact surface.
                // This activates real presentation and preserves the return slot.
                if !implicit
                    || match playback {
                        Some(playback) => !host
                            .finished(playback)
                            .map_err(|cause| record_host_error(events, cause))?,
                        None => false,
                    }
                {
                    host.show_on_window();
                }
                Ok(NativeReturn::Continue)
            }
            _ => Err(native_state_error("unsupported movie native control")),
        }
    }
}

fn legacy_movie_gain(requested: i32) -> i32 {
    let attenuation = match requested {
        ..=0 => -10_000,
        100.. => 0,
        _ => ((f64::from(requested) / 100.0).log10() * 3322.0) as i32,
    };
    (100.0 * 10_f64.powf(f64::from(attenuation) / 2000.0)).round() as i32
}

pub(super) fn record_host_error(
    events: &mut Vec<crate::LogicEvent>,
    cause: impl std::fmt::Display,
) -> cs2_script::ScriptError {
    let detail = format!("movie host failed: {cause}");
    if let Some(event) = events.last_mut() {
        event.detail.push_str(&format!(" {detail}"));
    } else {
        events.push(crate::LogicEvent {
            frame: 0,
            kind: "movie-host-error".into(),
            detail,
        });
    }
    native_state_error("movie host failed; see recorded native event diagnostic")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HeadlessPlayer;
    use std::path::Path;

    #[test]
    fn legacy_volume_uses_logarithmic_attenuation() {
        for (requested, gain) in [
            (-1, 0),
            (0, 0),
            (25, 10),
            (50, 32),
            (60, 43),
            (100, 100),
            (150, 100),
        ] {
            assert_eq!(legacy_movie_gain(requested), gain, "volume {requested}");
        }
    }

    #[test]
    fn movie_option_417_distinguishes_legacy_volume_from_explicit_handle() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let save_root =
            std::env::temp_dir().join(format!("cs2-movie-options-{}", std::process::id()));
        let mut player = HeadlessPlayer::open_with_save_root(root, save_root).unwrap();
        player.movie_resources.insert(22, "fixture.mpg".to_owned());
        player.movie_host.set_volume(81);

        player
            .with_host(|host| {
                assert_eq!(
                    host.movie_options_native(417, &60_i32.to_le_bytes())?,
                    NativeReturn::Continue,
                );
                assert_eq!(host.media.movie_host.as_deref().unwrap().volume(), 81);

                let explicit: Vec<_> = [22_u32, 60].into_iter().flat_map(u32::to_le_bytes).collect();
                assert_eq!(host.movie_options_native(417, &explicit)?, NativeReturn::Continue);
                assert_eq!(host.media.movie_host.as_deref().unwrap().volume(), 60);
                assert!(host.movie_options_native(417, &[0; 12]).is_err());
                assert!(host.movie_options_native(997, &[0; 4]).is_err());
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn movie_control_accepts_implicit_arguments_and_releases_the_current_movie() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let save_root =
            std::env::temp_dir().join(format!("cs2-movie-control-{}", std::process::id()));
        let mut player = HeadlessPlayer::open_with_save_root(root, save_root).unwrap();
        player
            .with_host(|host| {
                for index in 266..=269 {
                    assert_eq!(host.control_movie_native(index, &[])?, NativeReturn::Value(0));
                    assert!(host.control_movie_native(index, &[0; 2]).is_err());
                }
                assert_eq!(host.control_movie_native(270, &[])?, NativeReturn::Continue);
                assert!(host.control_movie_native(266, &[0; 4]).is_err());
                assert_eq!(host.control_movie_native(266, &[0; 8])?, NativeReturn::Value(0));
                host.media.movie_resources.insert(22, "fixture.mpg".to_owned());
                assert_eq!(host.control_movie_native(269, &[])?, NativeReturn::Value(0));
                assert_eq!(host.control_movie_native(268, &[])?, NativeReturn::Value(1));
                assert!(!host.media.movie_resources.contains_key(&22));
                assert_eq!(host.control_movie_native(268, &[])?, NativeReturn::Value(0));
                assert_eq!(
                    host.control_movie_native(268, &22_u32.to_le_bytes())?,
                    NativeReturn::Value(1),
                );
                Ok(())
            })
            .unwrap();
    }
}
