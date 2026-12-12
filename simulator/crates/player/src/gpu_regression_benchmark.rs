//! Opt-in hardware benchmark for texture lifetime, incremental text uploads and
//! ordered sprite batches. GPU completion is fenced without reading pixels.
use super::*;

#[test]
#[ignore = "hardware benchmark for packed, predecessor-only texture patches"]
fn benchmark_packed_patch() -> Result<()> {
    let _deferred = DeferredSceneReadback::begin();
    let _packed = PackedSceneScope::begin(true);
    let mut raster = Raster::new()?;
    raster.test_direct_output = true;
    let full = RasterRect { origin: [0; 2], size: [1024, 256] };
    let mut image = RgbaFrame::from_rgba8(1024, 256, vec![0; 1024 * 256 * 4])?;
    for sample in 0..420u64 {
        let patch = Rect::new(((sample * 13) % 1008) as i32, 80, 16, 32);
        image.replace_region_rgba_mut(patch, &[255, (sample % 251) as u8, 193, 223].repeat(16 * 32))?;
        let draws = [RasterJob { rect: full, source: Some(&image), atlas: None,
            operation: Draw::Copy { source_origin: [0; 2] } }];
        // Leave a row untouched so the full-cover seed shortcut cannot affect this measurement.
        let mut canvas = Canvas::new(1024, 257)?;
        let started = Instant::now();
        let (drawn, details) = crate::perf_detail::HostPerfDetails::capture(false, ||
            raster.draw_jobs(&mut canvas, &[full], &draws, RasterOutput::Canvas, false));
        let encoded = started.elapsed().as_micros();
        assert!(drawn?);
        let fence = raster.queue.submit(std::iter::empty::<wgpu::CommandBuffer>());
        raster.device.poll(wgpu::PollType::Wait { submission_index: Some(fence),
            timeout: Some(Duration::from_secs(5)) })?;
        let completed = started.elapsed().as_micros();
        if sample >= 120 {
            println!("packed_patch sample={sample} encode_us={encoded} completed_us={completed}");
            print!("{}", details.rows(0, sample, 0));
        }
        if sample == 0 || sample == 419 {
            assert_eq!(&canvas.try_pixels()?[..image.pixels().len()], image.pixels());
        }
    }
    Ok(())
}

#[test]
#[ignore = "hardware benchmark for an unchanged full-screen copy over changing CPU pixels"]
fn benchmark_covered_prefix() -> Result<()> {
    let _deferred = DeferredSceneReadback::begin();
    let mut raster = Raster::new()?;
    raster.test_direct_output = true;
    let size = [1920, 1080];
    let full = RasterRect { origin: [0; 2], size };
    let cover = RgbaFrame::from_rgba8(size[0], size[1], [31, 67, 137, 255].repeat(1920 * 1080))?;
    let draws = [RasterJob { rect: full, source: Some(&cover), atlas: None,
        operation: Draw::Copy { source_origin: [0; 2] } }];
    let blank = Canvas::new(size[0], size[1])?;
    let mut edited = Canvas::new(size[0], size[1])?;
    *edited.try_pixels_mut()?.last_mut().context("last pixel")? = 1;
    for sample in 0..420 {
        let mut canvas = if sample % 2 == 0 { blank.clone() } else { edited.clone() };
        let started = Instant::now();
        let (drawn, details) = crate::perf_detail::HostPerfDetails::capture(false, || {
            let result = raster.draw_jobs(&mut canvas, &[full], &draws, RasterOutput::Canvas, true);
            raster.native.commands.flush();
            result
        });
        let encoded = started.elapsed().as_micros();
        assert!(drawn?);
        let fence = raster.queue.submit(std::iter::empty::<wgpu::CommandBuffer>());
        raster.device.poll(wgpu::PollType::Wait { submission_index: Some(fence),
            timeout: Some(Duration::from_secs(5)) })?;
        let completed = started.elapsed().as_micros();
        if sample >= 120 {
            println!("covered_prefix sample={sample} encode_us={encoded} completed_us={completed}");
            print!("{}", details.rows(0, sample, 0));
        }
        if sample == 419 { assert_eq!(canvas.try_pixels()?, cover.pixels()); }
    }
    Ok(())
}

#[test]
#[ignore = "hardware benchmark: requires a real DX12 adapter"]
fn render_regression_hardware_benchmark() -> Result<()> {
    let _deferred = DeferredSceneReadback::begin();
    let mut raster = Some(Raster::new()?);
    raster.as_mut().expect("benchmark raster").test_direct_output = true;
    let warmup = 120u64;
    let samples = 300u64;
    let size = [1920, 1080];
    let full = RasterRect { origin: [0; 2], size };
    let background = RgbaFrame::from_rgba8(size[0], size[1], [29, 47, 71, 255].repeat(1920 * 1080))?;
    let sprite = RgbaFrame::from_rgba8(32, 32, [211, 137, 83, 171].repeat(32 * 32))?;
    for workload in ["text_patch", "ordered_sprites", "live_leases", "scaled_tinted_message",
                     "slot_repeat", "slot_patch", "asset_reload"] {
        let mut text = RgbaFrame::from_rgba8(1024, 256, [0; 4].repeat(1024 * 256))?;
        let slot = Arc::new(());
        let mut pixels = [37, 45, 79, 223].repeat(1024 * 256);
        let mut retained = VecDeque::new();
        for frame in 0..warmup + samples {
            let patch = Rect::new(((frame * 13) % 1008) as i32, 80, 16, 32);
            if matches!(workload, "text_patch" | "scaled_tinted_message") {
                text = text.replace_region_rgba(patch, &[255, (frame % 251) as u8, 193, 223].repeat(16 * 32))?;
            } else if matches!(workload, "slot_repeat" | "slot_patch" | "asset_reload") {
                // A new immutable allocation without an explicit dirty hint.
                if workload == "slot_patch" {
                    for y in 80..112 {
                        let start = (y * 1024 + patch.x as usize) * 4;
                        pixels[start..start + 16 * 4].fill((frame % 251) as u8);
                    }
                }
                text = RgbaFrame::from_rgba8(1024, 256, pixels.clone())?;
                text = if workload == "asset_reload" {
                    text.with_asset_source("fixture.hg3".into(), 0)
                } else {
                    text.with_upload_slot(slot.clone())
                };
            }
            let mut canvas = Canvas::new(size[0], size[1])?;
            let mut jobs = vec![RasterJob { rect: full, source: Some(&background), atlas: None,
                operation: Draw::Copy { source_origin: [0; 2] } }];
            if matches!(workload, "text_patch" | "slot_repeat" | "slot_patch" | "asset_reload") {
                jobs.push(RasterJob { rect: RasterRect { origin: [100, 700], size: [1024, 256] },
                    source: Some(&text), atlas: None,
                    operation: Draw::ImageSpan { source_origin: [0; 2], opacity: 255 } });
            } else if workload != "scaled_tinted_message" {
                for index in 0..64u32 {
                    jobs.push(RasterJob { rect: RasterRect {
                        origin: [(index % 16) * 96, (index / 16) * 96], size: [32, 32] },
                        source: Some(&sprite), atlas: None,
                        operation: Draw::ImageSpan { source_origin: [0; 2], opacity: 191 } });
                }
            }
            let started = Instant::now();
            let ((result, encoded_us), details) = crate::perf_detail::HostPerfDetails::capture(false, || {
                let result = raster.as_mut().expect("benchmark raster")
                    .draw_jobs(&mut canvas, &[full], &jobs, RasterOutput::Canvas, false);
                if workload == "scaled_tinted_message" {
                    RASTER.with_borrow_mut(|slot| *slot = raster.take());
                    let mut node = crate::SceneNode::new(9001, 48, 0, "benchmark message".into());
                    node.visible = true;
                    node.initialized = true;
                    node.size = [1024., 256.];
                    node.position = [-25., 300., 0.];
                    node.scale = [1.5, 1.5, 1.];
                    let drawn = crate::message_backend::draw_message_plane_with_tint(
                        &mut canvas, text.clone(), &node, [-3, 7], [1024, 256], 0xc0a0e080);
                    raster = RASTER.with_borrow_mut(Option::take);
                    if let Err(error) = drawn { return (Err(error), started.elapsed().as_micros()); }
                }
                raster.as_ref().expect("benchmark raster").native.commands.flush();
                (result, started.elapsed().as_micros())
            });
            assert!(result?, "hardware path rejected {workload}");
            // This empty submission is only a benchmark completion fence. It
            // neither reads pixels nor changes production command counters.
            let current = raster.as_ref().expect("benchmark raster");
            let completed = current.queue.submit(std::iter::empty::<wgpu::CommandBuffer>());
            current.device.poll(wgpu::PollType::Wait { submission_index: Some(completed),
                timeout: Some(Duration::from_secs(5)) }).context("wait for benchmark frame")?;
            let completed_us = started.elapsed().as_micros();
            if workload == "live_leases" {
                retained.push_back(canvas.share_snapshot());
                if retained.len() > 8 { retained.pop_front(); }
            }
            if frame >= warmup {
                println!("render_regression workload={workload} frame={} encode_us={encoded_us} completed_us={completed_us}", frame - warmup);
                print!("{}", details.rows(0, frame - warmup, 0));
            }
        }
    }
    Ok(())
}
