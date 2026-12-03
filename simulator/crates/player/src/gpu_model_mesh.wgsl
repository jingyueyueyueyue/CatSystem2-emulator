// Pixel-owned ordered mesh raster. Geometry clipping/projection and material
// selection stay in the shared CPU front end; coverage, SHD, depth and blend
// execute here without logical-canvas readback.
struct ModelParameters { region:vec4u, canvas:vec4u, material:vec4u, fog:vec4f }
struct ModelVertex { point:vec4f, uv_fog:vec4f, color:vec4f }
struct ModelResult { pixel:u32, depth:f32 }
@group(0) @binding(0) var<storage,read_write> model_pixels:array<u32>;
@group(0) @binding(1) var model_texture:texture_2d<u32>;
@group(0) @binding(2) var<storage,read> model_data:array<u32>;
@group(0) @binding(3) var<uniform> model_params:ModelParameters;
@group(0) @binding(4) var<storage,read_write> model_depth:array<f32>;
fn model_flag(mask:u32)->bool { return (model_params.canvas.w & mask)!=0u; }
fn model_load4(at:u32)->vec4f { return bitcast<vec4f>(vec4u(model_data[at],model_data[at+1u],model_data[at+2u],model_data[at+3u])); }
fn model_vertex(at:u32)->ModelVertex { return ModelVertex(model_load4(at),model_load4(at+4u),model_load4(at+8u)); }
fn model_top_left(a:vec2f,b:vec2f)->bool { return b.y<a.y || (b.y==a.y && b.x>a.x); }
fn model_unpack(value:u32)->vec4u { return vec4u(value,value>>8u,value>>16u,value>>24u)&vec4u(255u); }
fn model_pack(value:vec4u)->u32 { return value.x|(value.y<<8u)|(value.z<<16u)|(value.w<<24u); }
fn model_address(value:i32,size:i32,wrap:bool)->i32 {
    if !wrap { return clamp(value,0,size-1); }
    let remainder=value%size; return select(remainder,remainder+size,remainder<0);
}
fn model_texel(x:i32,y:i32,wrap:bool)->vec4u {
    let size=vec2i(textureDimensions(model_texture));
    return textureLoad(model_texture,vec2i(model_address(x,size.x,wrap),model_address(y,size.y,wrap)),0);
}
fn model_edge32(a:vec2f,b:vec2f,p:vec2f)->f32 { return (b.x-a.x)*(p.y-a.y)-(b.y-a.y)*(p.x-a.x); }
fn model_sample32(uv:vec2f,linear:bool)->vec4f {
    let size=vec2f(textureDimensions(model_texture));
    var u=uv%vec2f(1.); u=select(u,u+vec2f(1.),u<vec2f(0.));
    var coordinate=u*size;
    if !linear { return vec4f(model_texel(i32(floor(coordinate.x)),i32(floor(coordinate.y)),true))/255.; }
    coordinate-=vec2f(0.5); let base=vec2i(floor(coordinate)); let fraction=coordinate-floor(coordinate);
    let fx=fraction.x; let fy=fraction.y;
    let weights=array<f32,4>((1.-fx)*(1.-fy),fx*(1.-fy),(1.-fx)*fy,fx*fy);
    let offsets=array<vec2i,4>(vec2i(0,0),vec2i(1,0),vec2i(0,1),vec2i(1,1));
    var result=vec4f(0.);
    for(var i=0u;i<4u;i++) { let at=base+offsets[i]; result+=weights[i]*vec4f(model_texel(at.x,at.y,true))/255.; }
    return result;
}
fn model_mdl(vertices:array<ModelVertex,3>,point:vec2f,old:ModelResult)->ModelResult {
    let a=vertices[0].point.xy; let b=vertices[1].point.xy; let c=vertices[2].point.xy;
    let area=model_edge32(a,b,c);
    let edges=vec3f(model_edge32(b,c,point),model_edge32(c,a,point),model_edge32(a,b,point));
    let included=vec3<bool>(model_top_left(b,c),model_top_left(c,a),model_top_left(a,b));
    if any(edges<vec3f(0.)) || any((edges==vec3f(0.)) & !included) { return old; }
    let bary=edges/area;
    var z=0.; var inverse_w=0.;
    for(var i=0u;i<3u;i++) { z+=bary[i]*vertices[i].point.z/vertices[i].point.w; inverse_w+=bary[i]/vertices[i].point.w; }
    if z>old.depth || inverse_w<=0. { return old; }
    var color=vec4f(0.); var uv=vec2f(0.); var fog=0.;
    for(var i=0u;i<3u;i++) {
        color+=bary[i]/vertices[i].point.w*vertices[i].color;
        uv+=bary[i]/vertices[i].point.w*vertices[i].uv_fog.xy;
        fog+=bary[i]*vertices[i].uv_fog.z/vertices[i].point.w;
    }
    color=clamp(color/inverse_w,vec4f(0.),vec4f(1.)); uv/=inverse_w;
    if model_flag(4u) { color*=model_sample32(uv,model_flag(8u)); }
    if model_flag(32u) { let factor=clamp(fog,0.,1.); color=vec4f(color.xyz*factor+model_params.fog.xyz*(1.-factor),color.w); }
    let scaled=clamp(color*255.,vec4f(0.),vec4f(255.));
    let whole=floor(scaled);
    let source=vec4u(whole)+select(vec4u(0u),vec4u(1u),scaled-whole>=vec4f(0.5));
    if source.w<1u { return old; }
    let destination=model_unpack(old.pixel);
    let scale=select(255u-source.w,255u,model_params.material.y==2u);
    let pixel=model_pack(min((source*source.w+destination*scale+vec4u(127u))/255u,vec4u(255u)));
    return ModelResult(pixel,select(old.depth,z,model_flag(2u)));
}
// Every CSS operation follows the f64 reference's grouping, including each
// texture tap's divide by255 and the final float alpha blend. The helper is
// integer IEEE754 binary64, so mobile adapters do not need shader-f64.
fn model_di32(value:i32)->F64 {
    return dadd(dmul(d32(f32(value/65536)),d32(65536.)),d32(f32(value%65536)));
}
fn model_clamp64(value:F64,maximum:f32)->F64 {
    if dlt(value,d32(0.)) { return d32(0.); }
    if dlt(d32(maximum),value) { return d32(maximum); }
    return value;
}
fn model_edge64(a:vec2f,b:vec2f,p:vec2f)->F64 {
    return dsub(dmul(dsub(d32(b.x),d32(a.x)),dsub(d32(p.y),d32(a.y))),
                dmul(dsub(d32(b.y),d32(a.y)),dsub(d32(p.x),d32(a.x))));
}
fn model_top_left64(a:vec2f,b:vec2f)->bool {
    return dlt(d32(b.y),d32(a.y)) || (deq(d32(b.y),d32(a.y)) && dlt(d32(a.x),d32(b.x)));
}
fn model_sample64(uv:array<F64,2>,linear:bool,wrap:bool)->array<F64,4> {
    let size=textureDimensions(model_texture);
    let x=dsub(dmul(uv[0],d32(f32(size.x))),d32(0.5));
    let y=dsub(dmul(dsub(d32(1.),uv[1]),d32(f32(size.y))),d32(0.5));
    var result=array<F64,4>(d32(0.),d32(0.),d32(0.),d32(0.));
    if !linear {
        let texel=model_texel(dfloor_i32(dadd(x,d32(0.5))),dfloor_i32(dadd(y,d32(0.5))),wrap);
        for(var c=0u;c<4u;c++) { result[c]=ddiv(d32(f32(texel[c])),d32(255.)); }
        return result;
    }
    let x0=dfloor_i32(x); let y0=dfloor_i32(y);
    let fx=dsub(x,model_di32(x0)); let fy=dsub(y,model_di32(y0));
    let one_x=dsub(d32(1.),fx); let one_y=dsub(d32(1.),fy);
    let weights=array<F64,4>(dmul(one_x,one_y),dmul(fx,one_y),dmul(one_x,fy),dmul(fx,fy));
    let offsets=array<vec2i,4>(vec2i(0,0),vec2i(1,0),vec2i(0,1),vec2i(1,1));
    for(var i=0u;i<4u;i++) {
        let texel=model_texel(x0+offsets[i].x,y0+offsets[i].y,wrap);
        for(var c=0u;c<4u;c++) { result[c]=dadd(result[c],ddiv(dmul(weights[i],d32(f32(texel[c]))),d32(255.))); }
    }
    return result;
}
fn model_css(vertices:array<ModelVertex,3>,point:vec2f,old:ModelResult)->ModelResult {
    let a=vertices[0].point.xy; let b=vertices[1].point.xy; let c=vertices[2].point.xy;
    let area=model_edge64(a,b,c);
    let edges=array<F64,3>(model_edge64(b,c,point),model_edge64(c,a,point),model_edge64(a,b,point));
    let included=array<bool,3>(model_top_left64(b,c),model_top_left64(c,a),model_top_left64(a,b));
    var bary=array<F64,3>();
    for(var i=0u;i<3u;i++) {
        if dlt(edges[i],d32(0.)) || (deq(edges[i],d32(0.)) && !included[i]) { return old; }
        bary[i]=ddiv(edges[i],area);
    }
    var z64=d32(0.); var reciprocal=d32(0.);
    for(var i=0u;i<3u;i++) {
        z64=dadd(z64,dmul(bary[i],d32(vertices[i].point.z)));
        reciprocal=dadd(reciprocal,dmul(bary[i],d32(vertices[i].point.w)));
    }
    let z=df32(z64);
    if (model_flag(1u) && dlt(d32(old.depth),d32(z))) || deq(reciprocal,d32(0.)) { return old; }
    var color=array<F64,4>(d32(0.),d32(0.),d32(0.),d32(0.));
    var uv=array<F64,2>(d32(0.),d32(0.));
    for(var i=0u;i<3u;i++) {
        let weight=dmul(bary[i],d32(vertices[i].point.w));
        for(var c=0u;c<4u;c++) { color[c]=dadd(color[c],dmul(weight,d32(vertices[i].color[c]))); }
        for(var axis=0u;axis<2u;axis++) { uv[axis]=dadd(uv[axis],dmul(weight,d32(vertices[i].uv_fog[axis]))); }
    }
    for(var c=0u;c<4u;c++) { color[c]=model_clamp64(ddiv(color[c],reciprocal),1.); }
    if model_flag(4u) {
        for(var axis=0u;axis<2u;axis++) { uv[axis]=ddiv(uv[axis],reciprocal); }
        let texel=model_sample64(uv,model_flag(8u),model_flag(16u));
        for(var c=0u;c<4u;c++) { color[c]=dmul(color[c],texel[c]); }
    }
    if model_params.material.x!=0xffffffffu && dlt(dmul(color[3],d32(255.)),d32(f32(model_params.material.x))) { return old; }
    let destination=model_unpack(old.pixel); var packed=vec4u(0u);
    for(var c=0u;c<4u;c++) {
        let source=dmul(color[c],d32(255.)); var value=source;
        if model_params.material.y==1u {
            value=dadd(dmul(source,color[3]),dmul(d32(f32(destination[c])),dsub(d32(1.),color[3])));
        } else if model_params.material.y==2u { value=dadd(dmul(source,color[3]),d32(f32(destination[c]))); }
        // Adding0.5 first would misround nextDown(0.5), because that add
        // rounds to1. Compare the exact binary64 fractional part instead.
        let bounded=model_clamp64(value,255.); let whole=dfloor_i32(bounded);
        packed[c]=u32(whole)+select(0u,1u,dle(d32(0.5),dsub(bounded,model_di32(whole))));
    }
    return ModelResult(model_pack(packed),select(old.depth,z,model_flag(2u)));
}
@compute @workgroup_size(8,8)
fn clear_depth(@builtin(global_invocation_id) id:vec3u) {
    if id.x>=model_params.canvas.x || id.y>=model_params.canvas.y { return; }
    model_depth[id.y*model_params.canvas.x+id.x]=1.;
}
@compute @workgroup_size(8,8)
fn model_mesh(@builtin(global_invocation_id) id:vec3u) {
    if id.x>=model_params.region.z || id.y>=model_params.region.w { return; }
    let point=id.xy+model_params.region.xy; let at=point.y*model_params.canvas.x+point.x;
    let tile=(id.y/8u)*model_params.material.z+id.x/8u;
    let tile_at=model_data[1]+tile*2u; let start=model_data[tile_at]; let count=model_data[tile_at+1u];
    var result=ModelResult(model_pixels[at],model_depth[at]);
    for(var index=0u;index<count;index++) {
        let triangle=model_data[model_data[2]+start+index]; let base=model_data[0]+triangle*40u;
        let lower=vec2u(model_data[base+36u],model_data[base+37u]);
        let upper=lower+vec2u(model_data[base+38u],model_data[base+39u]);
        if any(point<lower) || any(point>=upper) { continue; }
        let vertices=array<ModelVertex,3>(model_vertex(base),model_vertex(base+12u),model_vertex(base+24u));
        if model_params.canvas.z==0u { result=model_css(vertices,vec2f(point),result); }
        else { result=model_mdl(vertices,vec2f(point),result); }
    }
    model_pixels[at]=result.pixel; model_depth[at]=result.depth;
}
