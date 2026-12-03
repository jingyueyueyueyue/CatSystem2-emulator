//! Real mesh raster sink: homogeneous clipping, perspective UVs, depth and
//! the recovered SHD equations. No proxy rectangle or guessed shader name.
use std::cell::RefCell;
use anyhow::{Result,anyhow,ensure};
use cs2_renderer::{Canvas,RgbaFrame};
use cs2_runtime::model_state::ModelTransformOverrides;
use super::css_dae::{Matrix,Camera,Node,Scene,multiply,transform};
use super::css_model::Owner;
use super::css_model_shader::{Shader,Diffuse,Texture,Cull,Blend};

#[derive(Clone,Copy,Default)]
struct Vertex{clip:[f32;4],uv:[f32;2],color:[f32;4]}
#[derive(Clone,Copy)]
struct Screen{point:[f32;3],rhw:f32,uv:[f32;2],color:[f32;4]}
fn inverse(matrix:Matrix)->Result<Matrix>{
    let mut rows=[[0f64;8];4];for r in 0..4{for c in 0..4{rows[r][c]=matrix[r][c] as f64;}rows[r][4+r]=1.;}
    for c in 0..4{let pivot=(c..4).max_by(|&a,&b|rows[a][c].abs().total_cmp(&rows[b][c].abs())).unwrap();
        ensure!(rows[pivot][c]!=0.,"singular DAE camera world matrix");rows.swap(c,pivot);let divisor=rows[c][c];for value in &mut rows[c]{*value/=divisor;}
        let row=rows[c];for r in 0..4{if r!=c{let factor=rows[r][c];for k in 0..8{rows[r][k]-=row[k]*factor;}}}
    }
    Ok(std::array::from_fn(|r|std::array::from_fn(|c|rows[r][c+4] as f32)))
}
fn clip(input:&[Vertex],plane:usize,out:&mut Vec<Vertex>){
    out.clear();
    let distance=|v:Vertex|match plane{0=>v.clip[0]+v.clip[3],1=>v.clip[3]-v.clip[0],2=>v.clip[1]+v.clip[3],3=>v.clip[3]-v.clip[1],4=>v.clip[2],_=>v.clip[3]-v.clip[2]};
    let Some(mut previous)=input.last().copied()else{return;};let mut before=distance(previous);
    for &next in input{let after=distance(next);
        if (before>=0.)!=(after>=0.){let t=before/(before-after);out.push(Vertex{clip:std::array::from_fn(|i|previous.clip[i]+t*(next.clip[i]-previous.clip[i])),uv:std::array::from_fn(|i|previous.uv[i]+t*(next.uv[i]-previous.uv[i])),color:std::array::from_fn(|i|previous.color[i]+t*(next.color[i]-previous.color[i]))});}
        if after>=0.{out.push(next);}previous=next;before=after;
    }
}

#[derive(PartialEq, Eq)]
struct WorldInput {
    parent: Option<usize>,
    local: [[u32; 4]; 4],
    channels: [[u32; 11]; 2],
    overrides: ModelTransformOverrides,
}

impl From<&Node> for WorldInput {
    fn from(node: &Node) -> Self {
        Self {
            parent: node.parent,
            local: node.local.map(|row| row.map(f32::to_bits)),
            channels: [node.channels.primary, node.channels.secondary],
            overrides: node.overrides.clone(),
        }
    }
}

#[derive(Default)]
struct DrawScratch {
    depth: Vec<f32>,
    world_inputs: Vec<WorldInput>,
    worlds: Vec<Matrix>,
    polygon: Vec<Vertex>,
    clipped: Vec<Vertex>,
}

impl DrawScratch {
    fn update_worlds(&mut self, scene: &Scene) -> Result<()> {
        if self.world_inputs.len() != scene.nodes.len()
            || self.world_inputs.iter().zip(&scene.nodes).any(|(key, node)| *key != WorldInput::from(node))
        {
            self.worlds = scene.worlds()?;
            self.world_inputs.clear();
            self.world_inputs.extend(scene.nodes.iter().map(WorldInput::from));
        }
        Ok(())
    }

}

thread_local! {
    static DRAW_SCRATCH: RefCell<DrawScratch> = RefCell::new(DrawScratch::default());
}

/// Frozen geometry and shared immutable texture leases. No live model,
/// resource router, task handle or VM crosses the scene worker boundary.
pub(crate) struct CssModelDraw { size: [u32; 2], batches: Vec<CssBatch> }
struct CssBatch { triangles: Vec<[Screen; 3]>, shader: Shader, texture: Option<RgbaFrame> }
fn copy_shader(shader: &Shader) -> Shader {
    Shader { diffuse: shader.diffuse, texture: shader.texture, blend: shader.blend,
        z_test: shader.z_test, z_write: shader.z_write, cull: shader.cull, wrap: shader.wrap,
        alpha_ref: shader.alpha_ref, linear: shader.linear }
}
impl CssModelDraw {
    pub(crate) fn empty(size: [u32; 2]) -> Self { Self { size, batches: Vec::new() } }
    pub(crate) fn draw(&self, canvas: &mut Canvas) -> Result<()> {
        DRAW_SCRATCH.with(|scratch| self.draw_with_scratch(canvas, &mut scratch.borrow_mut()))
    }
    fn draw_with_scratch(&self, canvas: &mut Canvas, scratch: &mut DrawScratch) -> Result<()> {
        ensure!([canvas.width(), canvas.height()] == self.size, "DAE immutable draw target dimensions changed");
        if self.batches.is_empty() { return Ok(()); }
        let count = (self.size[0] as usize).checked_mul(self.size[1] as usize)
            .filter(|&count| count <= 64 * 1024 * 1024).ok_or_else(|| anyhow!("DAE depth surface limit"))?;
        #[cfg(all(feature="gpu-raster",any(windows,target_os="android")))]
        if crate::gpu_raster::available() {
            use crate::gpu_raster::model_mesh::{ModelBatch,ModelEquation,ModelMaterial,ModelVertex,draw_model_mesh};
            let batches=self.batches.iter().map(|batch|ModelBatch {
                triangles:batch.triangles.iter().map(|triangle|triangle.map(|v|ModelVertex {
                    point:v.point,w:v.rhw,uv:v.uv,color:v.color,fog_w:0.,
                })).collect(), texture:batch.texture.as_ref(),
                material:ModelMaterial { equation:ModelEquation::Css,z_test:batch.shader.z_test,
                    z_write:batch.shader.z_write,blend:match batch.shader.blend { Blend::Opaque=>0,Blend::Alpha=>1,Blend::Add=>2 },
                    cull:match batch.shader.cull { Cull::None=>0,Cull::Clockwise=>1,Cull::CounterClockwise=>2 },
                    alpha_ref:batch.shader.alpha_ref,linear:batch.shader.linear,wrap:batch.shader.wrap,fog:None },
            }).collect::<Vec<_>>();
            if draw_model_mesh(canvas,&batches)? { return Ok(()); }
        }
        let mut oversized = Vec::new();
        let depth = if count <= 8 * 1024 * 1024 { &mut scratch.depth } else { &mut oversized };
        depth.clear(); depth.reserve_exact(count); depth.resize(count, 1.0);
        for batch in &self.batches { for &vertices in &batch.triangles {
            raster(canvas, depth, vertices, &batch.shader, batch.texture.as_ref())?;
        }}
        Ok(())
    }
}
pub(crate) fn capture(owner: &Owner, size: [u32; 2]) -> Result<CssModelDraw> {
    DRAW_SCRATCH.with(|scratch| capture_with_scratch(owner, size, &mut scratch.borrow_mut()))
}
pub(super) fn draw(owner: &Owner, canvas: &mut Canvas) -> Result<()> {
    DRAW_SCRATCH.with(|scratch| draw_with_scratch(owner, canvas, &mut scratch.borrow_mut()))
}
fn draw_with_scratch(owner: &Owner, canvas: &mut Canvas, scratch: &mut DrawScratch) -> Result<()> {
    let snapshot = capture_with_scratch(owner, [canvas.width(), canvas.height()], scratch)?;
    snapshot.draw_with_scratch(canvas, scratch)
}
fn capture_with_scratch(owner: &Owner, size: [u32; 2], scratch: &mut DrawScratch) -> Result<CssModelDraw> {
    let scene=owner.scene.as_ref().ok_or_else(||anyhow!("DAE draw has no live scene"))?;
    if scene.nodes.iter().all(|node|node.instances.is_empty()){return Ok(CssModelDraw::empty(size));}
    scratch.update_worlds(scene)?;
    let worlds=&scratch.worlds;let camera=owner.camera.ok_or_else(||anyhow!("legacy DAE has no explicitly selected camera; no default projection is invented"))?;
    let view=inverse(*worlds.get(camera).ok_or_else(||anyhow!("DAE selected camera node was released"))?)?;
    let projection=match scene.nodes[camera].camera.as_ref().ok_or_else(||anyhow!("DAE selected node is not a camera"))?{
        Camera::Perspective{yfov,aspect,near,far}=>{
            let aspect=aspect.unwrap_or(size[0] as f32/size[1] as f32);let y=1./(*yfov*0.5).tan();let z=*far/(*near-*far);
            [[y/aspect,0.,0.,0.],[0.,y,0.,0.],[0.,0.,z,-1.],[0.,0.,z**near,0.]]
        },
        Camera::Orthographic{xmag,ymag,near,far}=>[[1. / *xmag,0.,0.,0.],[0.,1. / *ymag,0.,0.],[0.,0.,1./(*near-*far),0.],[0.,0.,*near/(*near-*far),1.]],
    };
    let mut batches = Vec::new();
    let mut triangle_count = 0usize;
    let (polygon, clipped) = (&mut scratch.polygon, &mut scratch.clipped);
    for(index,node)in scene.nodes.iter().enumerate(){
        let mut current=Some(index);let mut visible=true;while let Some(i)=current{visible&=scene.nodes[i].visible;current=scene.nodes[i].parent;}if !visible{continue;}
        let matrix=multiply(multiply(worlds[index],view),projection);
        for instance in &node.instances{
            let mesh=scene.meshes.get(&instance.geometry).ok_or_else(||anyhow!("DAE instance mesh was not loaded"))?;
            for primitive in &mesh.primitives{
                let material_id=instance.materials.get(&primitive.material).ok_or_else(||anyhow!("DAE symbol {} lacks its actual bound material",primitive.material))?;
                let material=scene.materials.get(material_id).ok_or_else(||anyhow!("DAE bound material is absent"))?;
                let node_shader=owner.node_shaders.get(&index).filter(|s|!s.is_empty()).unwrap_or(&node.shader);
                let material_shader=owner.material_shaders.get(material_id).filter(|s|!s.is_empty()).unwrap_or(&material.shader);
                let name=if node_shader.is_empty(){material_shader}else{node_shader};
                let shader=owner.shaders.get(&(name.clone(),primitive.attributes)).ok_or_else(||anyhow!("DAE mesh has no loaded exact SHD program: {:?}",name))?;
                let texture=match shader.texture{Texture::None=>None,
                    Texture::Base=>Some(owner.base.as_ref().and_then(|(_,image)|image.as_ref()).ok_or_else(||anyhow!("DAE Shader reads missing tlts base image"))?),
                    Texture::Material=>Some(owner.images.get(material.texture.as_ref().ok_or_else(||anyhow!("DAE Shader reads tex0 but material has no image"))?).ok_or_else(||anyhow!("DAE material image is not loaded"))?),};
                let mut triangles = Vec::new();
                for triangle in primitive.vertices.chunks_exact(3){
                    let mut vertices = [Vertex::default(); 3];
                    for (output, vertex) in vertices.iter_mut().zip(triangle) {
                        let color=match shader.diffuse{Diffuse::Material=>material.color,Diffuse::Vertex=>vertex.color,Diffuse::Product=>std::array::from_fn(|i|material.color[i]*vertex.color[i])};
                        let position=transform([vertex.position[0],vertex.position[1],vertex.position[2],1.],matrix);
                        ensure!(position.iter().chain(color.iter()).all(|v|v.is_finite()),"DAE transformed vertex is nonfinite");
                        *output = Vertex{clip:position,uv:vertex.uv,color};
                    }
                    clip(&vertices, 0, polygon);
                    for plane in 1..6 {
                        if polygon.is_empty() { break; }
                        clip(polygon, plane, clipped);
                        std::mem::swap(polygon, clipped);
                    }
                    for i in 1..polygon.len().saturating_sub(1){
                        let vertices=[polygon[0],polygon[i],polygon[i+1]].map(|v|{
                            let rhw=1./v.clip[3];Screen{point:[(v.clip[0]*rhw+1.)*size[0] as f32*0.5,(1.-v.clip[1]*rhw)*size[1] as f32*0.5,v.clip[2]*rhw],rhw,uv:v.uv,color:v.color}
                        });
                        triangle_count = triangle_count.checked_add(1).filter(|count|
                            *count <= 128 * 1024 * 1024 / size_of::<[Screen; 3]>())
                            .ok_or_else(|| anyhow!("DAE immutable draw exceeds128MiB"))?;
                        triangles.push(vertices);
                    }
                }
                batches.push(CssBatch { triangles, shader: copy_shader(shader), texture: texture.cloned() });
            }
        }
    }Ok(CssModelDraw { size, batches })
}
fn edge(a:[f32;3],b:[f32;3],x:f64,y:f64)->f64{(b[0] as f64-a[0] as f64)*(y-a[1] as f64)-(b[1] as f64-a[1] as f64)*(x-a[0] as f64)}
fn top_left(a:[f32;3],b:[f32;3])->bool{b[1]<a[1]||(b[1]==a[1]&&b[0]>a[0])}
fn raster(canvas:&mut Canvas,depth:&mut[f32],mut v:[Screen;3],shader:&Shader,texture:Option<&RgbaFrame>)->Result<()>{
    canvas.try_pixels()?;
    ensure!(v.iter().all(|v|v.point.iter().chain(v.uv.iter()).chain([v.rhw].iter()).all(|f|f.is_finite())),"nonfinite DAE projected triangle");
    let mut area=edge(v[0].point,v[1].point,v[2].point[0] as f64,v[2].point[1] as f64);
    if area==0.{return Ok(());}if matches!(shader.cull,Cull::Clockwise)&&area>0.||matches!(shader.cull,Cull::CounterClockwise)&&area<0.{return Ok(());}
    if area<0.{v.swap(1,2);area=-area;}
    let bounds=|axis:usize,limit:u32|{
        (v.iter().map(|v|v.point[axis]).fold(f32::INFINITY,f32::min).ceil().clamp(0.,limit as f32) as i32,
         v.iter().map(|v|v.point[axis]).fold(f32::NEG_INFINITY,f32::max).ceil().clamp(0.,limit as f32) as i32)
    };
    let(left,right)=bounds(0,canvas.width());let(top,bottom)=bounds(1,canvas.height());
    let inclusion=[top_left(v[1].point,v[2].point),top_left(v[2].point,v[0].point),top_left(v[0].point,v[1].point)];
    for y in top..bottom{for x in left..right{
        let e=[edge(v[1].point,v[2].point,x as f64,y as f64),edge(v[2].point,v[0].point,x as f64,y as f64),edge(v[0].point,v[1].point,x as f64,y as f64)];
        if(0..3).any(|i|e[i]<0.||(e[i]==0.&&!inclusion[i])){continue;}let w=e.map(|e|e/area);
        let z=(0..3).map(|i|w[i]*v[i].point[2] as f64).sum::<f64>() as f32;let at=y as usize*canvas.width() as usize+x as usize;
        if shader.z_test&&z>depth[at]{continue;}
        let reciprocal=(0..3).map(|i|w[i]*v[i].rhw as f64).sum::<f64>();if reciprocal==0.{continue;}
        let mut color:[f64;4]=std::array::from_fn(|channel|((0..3).map(|i|w[i]*v[i].rhw as f64*v[i].color[channel] as f64).sum::<f64>()/reciprocal).clamp(0.,1.));
        if let Some(texture)=texture{
            let uv=std::array::from_fn(|axis|(0..3).map(|i|w[i]*v[i].rhw as f64*v[i].uv[axis] as f64).sum::<f64>()/reciprocal);
            let texel=sample(texture,uv,shader.wrap,shader.linear);for c in 0..4{color[c]*=texel[c];}
        }
        if shader.alpha_ref.is_some_and(|alpha|color[3]*255.<alpha as f64){continue;}
        let pixel=at*4;let pixels=canvas.try_pixels_mut()?;
        for channel in 0..4{
            let source=color[channel]*255.;let destination=pixels[pixel+channel] as f64;
            let value=match shader.blend{Blend::Opaque=>source,Blend::Alpha=>source*color[3]+destination*(1.-color[3]),Blend::Add=>source*color[3]+destination};
            pixels[pixel+channel]=value.round().clamp(0.,255.) as u8;
        }
        if shader.z_write{depth[at]=z;}
    }}Ok(())
}
fn sample(frame:&RgbaFrame,uv:[f64;2],wrap:bool,linear:bool)->[f64;4]{
    let width=frame.width() as i64;let height=frame.height() as i64;
    if width==0||height==0{return [0.;4];}
    let x=uv[0]*width as f64-0.5;let y=(1.-uv[1])*height as f64-0.5;
    let x0=x.floor() as i64;let y0=y.floor() as i64;let fx=x-x.floor();let fy=y-y.floor();
    let address=|v:i64,size:i64|if wrap{v.rem_euclid(size)}else{v.clamp(0,size-1)};
    if !linear{
        let at=(address((y+0.5).floor() as i64,height)*width+address((x+0.5).floor() as i64,width)) as usize*4;
        return std::array::from_fn(|c|frame.pixels()[at+c] as f64/255.);
    }
    let mut result=[0.;4];
    for(px,py,weight)in[(x0,y0,(1.-fx)*(1.-fy)),(x0+1,y0,fx*(1.-fy)),(x0,y0+1,(1.-fx)*fy),(x0+1,y0+1,fx*fy)]{
        let at=(address(py,height)*width+address(px,width)) as usize*4;
        for c in 0..4{result[c]+=weight*frame.pixels()[at+c] as f64/255.;}
    }result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::css_dae::{Instance, Material, Mesh, Primitive, Vertex as MeshVertex, identity};

    #[test]
    fn sidecar_css_cached_draw_matches_fresh_with_live_transforms_and_resized_depth() -> Result<()> {
        let node = || Node {
            id: Vec::new(), name: Vec::new(), parent: None, local: identity(),
            channels: Default::default(), overrides: Default::default(), instances: Vec::new(),
            camera: None, shader: Vec::new(), visible: true,
        };
        let mut parent = node();
        parent.camera = Some(Camera::Orthographic { xmag: 1.0, ymag: 1.0, near: 0.0, far: 1.0 });
        let mut child = node();
        child.parent = Some(0);
        child.instances.push(Instance { geometry: "mesh".into(), materials: [("symbol".into(), "material".into())].into() });
        let vertices = [[-1.5, -0.8, -0.25], [0.8, -0.8, -0.25], [0.0, 0.8, -0.25]]
            .map(|position| MeshVertex { position, uv: [0.0; 2], color: [1.0; 4] }).to_vec();
        let scene = Scene {
            nodes: vec![parent, child],
            meshes: [("mesh".into(), Mesh { primitives: vec![Primitive { vertices, material: "symbol".into(), attributes: 0 }] })].into(),
            materials: [("material".into(), Material {
                id: Vec::new(), name: Vec::new(), color: [1.0, 0.0, 0.0, 1.0], texture: None, shader: b"shader".to_vec(),
            })].into(),
        };
        let shader = Shader {
            diffuse: Diffuse::Material, texture: Texture::None, blend: Blend::Opaque,
            z_test: true, z_write: true, cull: Cull::None, wrap: false, alpha_ref: None, linear: false,
        };
        let mut owner = Owner { camera: Some(0), scene: Some(scene), shaders: [((b"shader".to_vec(), 0), shader)].into(), ..Default::default() };
        let mut scratch = DrawScratch::default();
        let mut canvas = Canvas::new(8, 8)?;
        draw_with_scratch(&owner, &mut canvas, &mut scratch)?;
        let initial = canvas.pixels().to_vec();
        assert!(initial.contains(&255));
        // The worker consumes only the frozen draw. Subsequent owner edits,
        // scene release and mutable task state cannot affect that frame.
        let frozen = capture_with_scratch(&owner, [8, 8], &mut scratch)?;
        owner.scene.as_mut().unwrap().materials.get_mut("material").unwrap().color = [0.0, 1.0, 0.0, 1.0];
        let frozen_pixels = std::thread::spawn(move || -> Result<Vec<u8>> {
            let mut output = Canvas::new(8, 8)?; frozen.draw(&mut output)?;
            Ok(output.try_pixels()?.to_vec())
        }).join().expect("CSS descriptor worker")?;
        assert_eq!(frozen_pixels, initial);
        owner.scene.as_mut().unwrap().materials.get_mut("material").unwrap().color = [1.0, 0.0, 0.0, 1.0];
        let worlds = scratch.worlds.as_ptr();
        let depth = scratch.depth.as_ptr();
        draw_with_scratch(&owner, &mut canvas, &mut scratch)?;
        assert_eq!(scratch.worlds.as_ptr(), worlds);
        assert_eq!(scratch.depth.as_ptr(), depth);

        owner.scene.as_mut().unwrap().nodes[1].channels.primary[2] = (-0.5_f32).to_bits();
        for (width, height) in [(8, 8), (4, 6), (8, 8)] {
            let mut reused = Canvas::new(width, height)?;
            let mut fresh = Canvas::new(width, height)?;
            draw_with_scratch(&owner, &mut reused, &mut scratch)?;
            draw_with_scratch(&owner, &mut fresh, &mut DrawScratch::default())?;
            assert!(reused.pixels().contains(&255));
            assert_eq!(reused.pixels(), fresh.pixels());
        }
        assert_eq!(scratch.depth.as_ptr(), depth);
        assert!(scratch.depth.contains(&0.75));
        Ok(())
    }
}
