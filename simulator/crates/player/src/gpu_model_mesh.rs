//! Ordered mesh compute preserves the per-model depth surface and material
//! order while retaining the packed logical canvas on the shared device.
use super::{Raster, RasterRect, RASTER, UPLOAD, buffer, device_frame};
use anyhow::{Context, Result, bail};
use cs2_renderer::{Canvas, RgbaFrame};
use std::sync::{Arc, atomic::Ordering};

#[derive(Clone, Copy, Debug)]
pub(in crate) struct ModelVertex {
    pub point: [f32; 3],
    /// CSS stores reciprocal W; MDL retains clip W for its original f32 order.
    pub w: f32,
    pub uv: [f32; 2],
    pub color: [f32; 4],
    pub fog_w: f32,
}
pub(in crate) type ModelTriangle = [ModelVertex; 3];

#[derive(Clone, Copy, Debug)]
pub(in crate) enum ModelEquation { Css, Mdl }

#[derive(Clone, Copy, Debug)]
pub(in crate) struct ModelMaterial {
    pub equation: ModelEquation,
    pub z_test: bool,
    pub z_write: bool,
    /// 0 opaque, 1 source alpha, 2 additive.
    pub blend: u32,
    /// 0 none, 1 clockwise, 2 counterclockwise.
    pub cull: u32,
    pub alpha_ref: Option<u8>,
    pub linear: bool,
    pub wrap: bool,
    pub fog: Option<[f32; 3]>,
}

pub(in crate) struct ModelBatch<'a> {
    pub triangles: Vec<ModelTriangle>,
    pub texture: Option<&'a RgbaFrame>,
    pub material: ModelMaterial,
}

struct Prepared {
    region: RasterRect,
    geometry: Vec<u8>,
}
fn words(bytes: &mut Vec<u8>, values: impl IntoIterator<Item = u32>) {
    bytes.extend(values.into_iter().flat_map(u32::to_le_bytes));
}
fn edge64(a: [f32; 3], b: [f32; 3], p: [f32; 3]) -> f64 {
    (f64::from(b[0])-f64::from(a[0]))*(f64::from(p[1])-f64::from(a[1]))
        -(f64::from(b[1])-f64::from(a[1]))*(f64::from(p[0])-f64::from(a[0]))
}
fn edge32(a: [f32; 3], b: [f32; 3], p: [f32; 3]) -> f32 {
    (b[0]-a[0])*(p[1]-a[1])-(b[1]-a[1])*(p[0]-a[0])
}
/// Bound every unnormalized f32 product/sum before choosing the hardware
/// MDL path. Finite vertices alone do not rule out reciprocal-W overflow or
/// NaN from an Inf/Inf interpolant. These rare domains use the reference.
fn admit_mdl_f32(input:&ModelTriangle,area:f64,material:&ModelMaterial)->Result<()> {
    let ceiling=f64::from(f32::MAX)/32.;
    if area.abs()<f64::from(f32::MIN_POSITIVE) { bail!("mdl_subnormal_edge_domain"); }
    let extent:[f64;2]=std::array::from_fn(|axis| {
        let lower=input.iter().map(|v|f64::from(v.point[axis])).fold(f64::INFINITY,f64::min);
        let upper=input.iter().map(|v|f64::from(v.point[axis])).fold(f64::NEG_INFINITY,f64::max);
        upper-lower
    });
    // At a tested pixel each coordinate lies inside the vertex bounds.
    // Factor4 covers both edge products and f32 operation rounding.
    let edge_bound=4.*extent[0]*extent[1];
    let bary_bound=(edge_bound/area.abs()).max(1.)*2.;
    let min_w=input.iter().map(|v|f64::from(v.w)).fold(f64::INFINITY,f64::min);
    let inverse_sum=3.*bary_bound/min_w;
    let maximum=|select:fn(&ModelVertex)->f32|input.iter().map(|v|f64::from(select(v)).abs()).fold(0.,f64::max);
    let depth=maximum(|v|v.point[2]); let fog=maximum(|v|v.fog_w);
    let attribute=input.iter().flat_map(|v|v.color.into_iter().chain(v.uv))
        .map(|v|f64::from(v).abs()).fold(0.,f64::max);
    if input.iter().any(|v|!v.w.recip().is_normal())
        || extent.iter().any(|&value|value>ceiling)
        || [edge_bound,bary_bound,inverse_sum,bary_bound*depth,bary_bound*fog,
            inverse_sum*depth,inverse_sum*fog,inverse_sum*attribute,attribute]
            .iter().any(|&value|!value.is_finite()||value>ceiling)
        || material.fog.is_some_and(|rgb|rgb.iter().any(|&v|!v.is_finite()||f64::from(v).abs()>ceiling/255.)) {
        bail!("mdl_nonfinite_intermediate_domain");
    }
    Ok(())
}
fn prepare(size: [u32; 2], batch: &ModelBatch<'_>) -> Result<Option<Prepared>> {
    if size.contains(&0) { return Ok(None); }
    if batch.triangles.len() > 262_144 { bail!("model_triangle_limit"); }
    let mut triangles = Vec::new(); let mut bounds = Vec::new();
    let mut region = None::<RasterRect>;
    for &input in &batch.triangles {
        if input.iter().any(|v| v.point.iter().chain(&v.uv).chain(&v.color)
            .chain([v.w, v.fog_w].iter()).any(|x| !x.is_finite())) { bail!("nonfinite_model_vertex"); }
        // Positive homogeneous W makes perspective attributes a convex
        // combination. Keep software-f64 texture addresses in its proven
        // signed-i32 floor domain; unusual assets retain the f64 reference.
        if input.iter().any(|v| v.w <= 0.) { bail!("model_nonpositive_w"); }
        if let Some(texture) = batch.texture {
            let extent = texture.width().max(texture.height()).max(1) as f64;
            if input.iter().flat_map(|v|v.uv).any(|uv|f64::from(uv).abs()*extent > 536_870_000.) {
                bail!("model_texture_address_domain");
            }
        }
        let mut input = input;
        let area = match batch.material.equation {
            ModelEquation::Css => edge64(input[0].point, input[1].point, input[2].point),
            ModelEquation::Mdl => f64::from(edge32(input[0].point, input[1].point, input[2].point)),
        };
        if area == 0. || !area.is_finite() || batch.material.cull == 1 && area > 0.
            || batch.material.cull == 2 && area < 0. { continue; }
        if matches!(batch.material.equation,ModelEquation::Mdl) {
            admit_mdl_f32(&input,area,&batch.material)?;
        }
        if area < 0. { input.swap(1, 2); }
        let lower: [u32; 2] = std::array::from_fn(|axis| input.iter().map(|v| v.point[axis])
            .fold(f32::INFINITY, f32::min).ceil().clamp(0., size[axis] as f32) as u32);
        let upper: [u32; 2] = std::array::from_fn(|axis| {
            let maximum = input.iter().map(|v| v.point[axis]).fold(f32::NEG_INFINITY, f32::max);
            let exclusive = match batch.material.equation {
                ModelEquation::Css => maximum.ceil(),
                ModelEquation::Mdl => maximum.floor() + 1.,
            };
            exclusive.clamp(0., size[axis] as f32) as u32
        });
        if (0..2).any(|axis| lower[axis] >= upper[axis]) { continue; }
        let rect = RasterRect { origin: lower, size: std::array::from_fn(|axis| upper[axis]-lower[axis]) };
        region = Some(region.map_or(rect, |all| all.union(rect)));
        for vertex in input {
            words(&mut triangles, [vertex.point[0], vertex.point[1], vertex.point[2], vertex.w,
                vertex.uv[0], vertex.uv[1], vertex.fog_w, 0.,
                vertex.color[0], vertex.color[1], vertex.color[2], vertex.color[3]].map(f32::to_bits));
        }
        words(&mut triangles, [rect.origin[0], rect.origin[1], rect.size[0], rect.size[1]]);
        bounds.push(rect);
    }
    let Some(region) = region else { return Ok(None); };
    let columns = region.size[0].div_ceil(8); let rows = region.size[1].div_ceil(8);
    let tile_count = u64::from(columns)*u64::from(rows);
    if tile_count > 1_048_576 { bail!("model_tile_limit"); }
    let mut counts = vec![0u32; tile_count as usize];
    let mut ranges = Vec::with_capacity(bounds.len()); let mut total = 0usize;
    for rect in bounds {
        let start: [u32; 2] = std::array::from_fn(|axis| (rect.origin[axis]-region.origin[axis])/8);
        let end: [u32; 2] = std::array::from_fn(|axis| (rect.origin[axis]+rect.size[axis]-region.origin[axis]).div_ceil(8));
        total = total.checked_add(((end[0]-start[0])*(end[1]-start[1])) as usize)
            .filter(|&value| value <= 8*1024*1024).context("model_tile_index_limit")?;
        for y in start[1]..end[1] { for x in start[0]..end[0] { counts[(y*columns+x) as usize] += 1; } }
        ranges.push((start,end));
    }
    let mut tiles = Vec::with_capacity(counts.len()*8); let mut cursors = Vec::with_capacity(counts.len());
    let mut offset = 0;
    for count in counts { words(&mut tiles,[offset,count]); cursors.push(offset); offset += count; }
    let mut packed = vec![0u32; total];
    for (triangle,(start,end)) in ranges.into_iter().enumerate() {
        for y in start[1]..end[1] { for x in start[0]..end[0] {
            let cursor = &mut cursors[(y*columns+x) as usize]; packed[*cursor as usize] = triangle as u32; *cursor += 1;
        } }
    }
    let triangle_start=4; let tile_start=triangle_start+triangles.len() as u32/4;
    let index_start=tile_start+tiles.len() as u32/4;
    let mut geometry=Vec::with_capacity(16+triangles.len()+tiles.len()+total*4);
    words(&mut geometry,[triangle_start,tile_start,index_start,0]);
    geometry.extend(triangles); geometry.extend(tiles); words(&mut geometry,packed);
    Ok(Some(Prepared { region, geometry }))
}

struct BatchBuffers { parameters: wgpu::Buffer, geometry: wgpu::Buffer }
impl BatchBuffers {
    fn new(device: &wgpu::Device) -> Self {
        Self { parameters: buffer(device,64,wgpu::BufferUsages::UNIFORM|wgpu::BufferUsages::COPY_DST),
            geometry: buffer(device,16,UPLOAD) }
    }
    fn upload(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, prepared: &Prepared, parameters: &[u8]) {
        if self.geometry.size() < prepared.geometry.len() as u64 { self.geometry=buffer(device,prepared.geometry.len() as u64,UPLOAD); }
        queue.write_buffer(&self.geometry,0,&prepared.geometry);
        queue.write_buffer(&self.parameters,0,parameters);
    }
}
pub(super) struct ModelMeshRaster {
    draw: wgpu::ComputePipeline, clear: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout, depth: wgpu::Buffer, batches: Vec<BatchBuffers>,
}
impl ModelMeshRaster {
    fn new(device: &wgpu::Device) -> Result<Self> {
        let _validation = super::lock_validation_scope(); device.push_error_scope(wgpu::ErrorFilter::Validation);
        let source = concat!(include_str!("gpu_model_softfloat.wgsl"),"\n",include_str!("gpu_model_mesh.wgsl"));
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("CS2 model depth and SHD"),
            source: wgpu::ShaderSource::Wgsl(source.into()) });
        // Share one explicit layout so the depth initializer and both model
        // equations can use the same material/geometry bindings.
        let storage = |binding,read_only| wgpu::BindGroupLayoutEntry { binding,visibility:wgpu::ShaderStages::COMPUTE,
            ty:wgpu::BindingType::Buffer { ty:wgpu::BufferBindingType::Storage { read_only },has_dynamic_offset:false,min_binding_size:None },count:None };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor { label:Some("CS2 model bindings"),entries:&[
            storage(0,false), wgpu::BindGroupLayoutEntry { binding:1,visibility:wgpu::ShaderStages::COMPUTE,
                ty:wgpu::BindingType::Texture { sample_type:wgpu::TextureSampleType::Uint,view_dimension:wgpu::TextureViewDimension::D2,multisampled:false },count:None },
            storage(2,true), wgpu::BindGroupLayoutEntry { binding:3,visibility:wgpu::ShaderStages::COMPUTE,
                ty:wgpu::BindingType::Buffer { ty:wgpu::BufferBindingType::Uniform,has_dynamic_offset:false,min_binding_size:None },count:None },
            storage(4,false),
        ] });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label:Some("CS2 model layout"),bind_group_layouts:&[&layout],push_constant_ranges:&[] });
        let pipeline = |entry| device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor { label:Some(entry),layout:Some(&pipeline_layout),module:&module,
            entry_point:Some(entry),compilation_options:Default::default(),cache:None });
        let draw = pipeline("model_mesh"); let clear = pipeline("clear_depth");
        if let Some(error) = pollster::block_on(device.pop_error_scope()) { bail!("compile model mesh: {error}"); }
        Ok(Self { draw,clear,layout,depth:buffer(device,4,UPLOAD),batches:Vec::new() })
    }
}

pub(in crate) fn draw_model_mesh(canvas: &mut Canvas, batches: &[ModelBatch<'_>]) -> Result<bool> {
    if batches.iter().all(|batch| batch.triangles.is_empty()) { return Ok(true); }
    RASTER.with_borrow_mut(|slot| {
        let Some(raster) = slot.as_mut() else { return Ok(false); };
        match raster.draw_model_mesh(canvas,batches) {
            Ok(()) => Ok(true),
            Err(error) => { super::scene_cpu_fallback(&format!("model_mesh: {error:#}")); Ok(false) }
        }
    })
}
impl Raster {
    fn draw_model_mesh(&mut self, canvas: &mut Canvas, batches: &[ModelBatch<'_>]) -> Result<()> {
        if self.failed.load(Ordering::Relaxed) || !self.direct_output_enabled() { bail!("model_device_unavailable"); }
        let size = [canvas.width(),canvas.height()]; let bytes = u64::from(size[0])*u64::from(size[1])*4;
        if size.contains(&0) { return Ok(()); }
        let limits = self.device.limits();
        let limit = limits.max_buffer_size.min(u64::from(limits.max_storage_buffer_binding_size));
        if bytes > limit || size.iter().any(|axis| axis.div_ceil(8) > limits.max_compute_workgroups_per_dimension) { bail!("model_target_limit"); }
        if let Some(previous)=device_frame(canvas) && !Arc::ptr_eq(&previous.failed,&self.failed) { bail!("model_foreign_generation"); }
        let prepared = batches.iter().map(|batch| prepare(size,batch)).collect::<Result<Vec<_>>>()?;
        if prepared.iter().all(Option::is_none) { return Ok(()); }
        for (batch,prepared) in batches.iter().zip(&prepared) {
            if batch.texture.is_some_and(|texture| texture.width()==0 || texture.height()==0 || !self.accepts_texture(texture)) { bail!("model_texture_limit"); }
            if let Some(prepared)=prepared && prepared.geometry.len() as u64 > limit { bail!("model_geometry_buffer_limit"); }
        }
        if self.model_mesh.is_none() { self.model_mesh=Some(ModelMeshRaster::new(&self.device).map_err(|error|format!("{error:#}"))); }
        if let Some(Err(error))=&self.model_mesh { bail!("{error}"); }
        self.native.commands.flush();
        let previous=device_frame(canvas).map(super::DeviceFrame::packed_buffer).transpose()?;
        self.ensure_target_size(bytes); self.full_target=None;
        let sources:Vec<_>=batches.iter().map(|batch|self.source_texture(batch.texture)).collect();
        let mut encoder=super::profiled_command_encoder(&self.device,&Default::default());
        if let Some(previous)=previous { encoder.copy_buffer_to_buffer(&previous,0,&self.target,0,bytes); }
        else { self.queue.write_buffer(&self.target,0,canvas.try_pixels()?); }
        let mesh=self.model_mesh.as_mut().unwrap().as_mut().map_err(|error|anyhow::anyhow!("{error}"))?;
        if mesh.depth.size()<bytes { mesh.depth=buffer(&self.device,bytes,UPLOAD); }
        while mesh.batches.len()<batches.len() { mesh.batches.push(BatchBuffers::new(&self.device)); }
        let mut initialized=false;
        for (index,(batch,prepared)) in batches.iter().zip(&prepared).enumerate() {
            let Some(prepared)=prepared else {continue;}; let material=batch.material;
            let flags=u32::from(material.z_test)|(u32::from(material.z_write)<<1)|(u32::from(batch.texture.is_some())<<2)
                |(u32::from(material.linear)<<3)|(u32::from(material.wrap)<<4)|(u32::from(material.fog.is_some())<<5);
            let mut parameters=Vec::with_capacity(64);
            words(&mut parameters,[prepared.region.origin[0],prepared.region.origin[1],prepared.region.size[0],prepared.region.size[1],
                size[0],size[1],u32::from(matches!(material.equation,ModelEquation::Mdl)),flags,
                material.alpha_ref.map_or(u32::MAX,u32::from),material.blend,prepared.region.size[0].div_ceil(8),0]);
            words(&mut parameters,material.fog.unwrap_or([0.;3]).into_iter().chain([0.]).map(f32::to_bits));
            let buffers=&mut mesh.batches[index]; buffers.upload(&self.device,&self.queue,prepared,&parameters);
            let bindings=super::profiled_bind_group(&self.device,&wgpu::BindGroupDescriptor { label:Some("CS2 model mesh batch"),layout:&mesh.layout,entries:&[
                wgpu::BindGroupEntry{binding:0,resource:self.target.as_entire_binding()},wgpu::BindGroupEntry{binding:1,resource:wgpu::BindingResource::TextureView(&sources[index])},
                wgpu::BindGroupEntry{binding:2,resource:buffers.geometry.as_entire_binding()},wgpu::BindGroupEntry{binding:3,resource:buffers.parameters.as_entire_binding()},
                wgpu::BindGroupEntry{binding:4,resource:mesh.depth.as_entire_binding()},
            ] });
            if !initialized {
                let mut pass=encoder.begin_compute_pass(&Default::default()); pass.set_bind_group(0,&bindings,&[]);
                pass.set_pipeline(&mesh.clear);pass.dispatch_workgroups(size[0].div_ceil(8),size[1].div_ceil(8),1);initialized=true;
            }
            let mut pass=encoder.begin_compute_pass(&Default::default()); pass.set_bind_group(0,&bindings,&[]);
            pass.set_pipeline(&mesh.draw);pass.dispatch_workgroups(prepared.region.size[0].div_ceil(8),prepared.region.size[1].div_ceil(8),1);
        }
        super::submit_gpu_commands(&self.queue,Some(encoder.finish())); self.native_frame=None;
        canvas.set_deferred_device_pixels(self.publish_device_frame(size,true));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn material(equation:ModelEquation)->ModelMaterial {
        ModelMaterial { equation,z_test:true,z_write:true,blend:1,cull:0,
            alpha_ref:None,linear:false,wrap:false,fog:None }
    }
    fn triangle(z:f32)->ModelTriangle {
        [[0.,0.,z],[8.,0.,z],[0.,8.,z]].map(|point|ModelVertex {
            point,w:1.,uv:[0.5;2],color:[1.;4],fog_w:1.,
        })
    }
    fn read(bytes:&[u8],at:usize)->u32 {
        u32::from_le_bytes(bytes[at*4..at*4+4].try_into().unwrap())
    }
    #[test]
    fn mesh_bins_preserve_material_order_and_original_pixel_bounds() -> Result<()> {
        for equation in [ModelEquation::Css,ModelEquation::Mdl] {
            let batch=ModelBatch { triangles:vec![triangle(0.7),triangle(0.3),triangle(0.8)],
                texture:None,material:material(equation) };
            let prepared=prepare([16,16],&batch)?.unwrap();
            let size=if matches!(equation,ModelEquation::Css) {8}else{9};
            assert_eq!(prepared.region.origin,[0,0]); assert_eq!(prepared.region.size,[size,size]);
            let data=&prepared.geometry; let triangle_at=read(data,0) as usize;
            assert_eq!(f32::from_bits(read(data,triangle_at+2)),0.7);
            assert_eq!(f32::from_bits(read(data,triangle_at+40+2)),0.3);
            assert_eq!(f32::from_bits(read(data,triangle_at+80+2)),0.8);
            let tile_at=read(data,1) as usize; let index_at=read(data,2) as usize;
            for tile in 0..prepared.region.size[0].div_ceil(8).pow(2) as usize {
                let start=read(data,tile_at+tile*2) as usize;
                let count=read(data,tile_at+tile*2+1) as usize;
                assert_eq!(count,3);
                assert_eq!((0..count).map(|i|read(data,index_at+start+i)).collect::<Vec<_>>(),[0,1,2]);
            }
        }
        Ok(())
    }
    #[test]
    fn mesh_culling_and_precise_css_address_admission_are_explicit() -> Result<()> {
        let mut batch=ModelBatch { triangles:vec![triangle(0.5)],texture:None,material:material(ModelEquation::Css) };
        batch.material.cull=1;
        assert!(prepare([16,16],&batch)?.is_none());
        batch.material.cull=2;
        assert!(prepare([16,16],&batch)?.is_some());
        batch.triangles[0].swap(1,2);
        assert!(prepare([16,16],&batch)?.is_none());
        batch.material.cull=0;
        batch.triangles[0][0].color[2]=f32::NAN;
        assert!(prepare([16,16],&batch).is_err());
        batch.triangles=vec![triangle(0.5)];
        let frame=RgbaFrame::from_rgba8(1,1,vec![255;4])?;
        batch.texture=Some(&frame);batch.triangles[0][1].uv=[f32::MAX;2];
        assert!(prepare([16,16],&batch).is_err(),"unbounded i64 UVs keep the f64 CPU reference");
        Ok(())
    }
    #[test]
    fn mdl_finite_inputs_do_not_authorize_nonfinite_intermediate_math() -> Result<()> {
        let mut batch=ModelBatch {triangles:vec![triangle(0.5)],texture:None,material:material(ModelEquation::Mdl)};
        assert!(prepare([16,16],&batch)?.is_some());
        batch.triangles[0][0].w=f32::from_bits(1);
        assert!(prepare([16,16],&batch).is_err(),"finite tiny W would overflow reciprocal interpolation");
        batch.triangles=vec![triangle(0.5)];batch.triangles[0][1].color=[f32::MAX;4];
        assert!(prepare([16,16],&batch).is_err(),"finite colors can overflow unnormalized barycentric products");
        batch.triangles=vec![triangle(0.5)];batch.material.fog=Some([f32::INFINITY,0.,0.]);
        assert!(prepare([16,16],&batch).is_err());
        Ok(())
    }
    #[test]
    fn model_shader_has_portable_binary64_and_three_storage_bindings() -> Result<()> {
        let source=concat!(include_str!("gpu_model_softfloat.wgsl"),"\n",include_str!("gpu_model_mesh.wgsl"));
        let module=naga::front::wgsl::parse_str(source)?;
        naga::valid::Validator::new(naga::valid::ValidationFlags::all(),naga::valid::Capabilities::empty()).validate(&module)?;
        assert_eq!(module.global_variables.iter().filter(|(_,v)|matches!(v.space,naga::AddressSpace::Storage{..})).count(),3);
        Ok(())
    }
}
