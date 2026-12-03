'use strict';
/* WebGPU renderer for the hero's 3D scene: one pipeline of world-space line segments, one of instanced sprites
   (disc, ring, cross) drawn as flat shapes. The camera looks along +z from eye height; a lens shift puts the horizon
   at 60% of the canvas height. scene.js builds the geometry and falls back to Canvas 2D when WebGPU is missing. */
const CAM = { fov: 40, eyeY: 1.25, shift: -.2 };
CAM.f = 1 / Math.tan(CAM.fov * Math.PI / 360);

const WGSL = `
struct U { cam: vec4f, eye: vec4f };            // cam: f, aspect, eyeY, shift; eye.x: camera x
@group(0) @binding(0) var<uniform> u: U;
fn proj(p: vec3f) -> vec4f {
  return vec4f((p.x - u.eye.x) * u.cam.x / u.cam.y, u.cam.x * (p.y - u.cam.z) + u.cam.w * p.z, p.z - 0.1, p.z);
}
struct LO { @builtin(position) pos: vec4f, @location(0) col: vec4f };
@vertex fn vline(@location(0) p: vec3f, @location(1) c: vec4f) -> LO { return LO(proj(p), c); }
@fragment fn fline(i: LO) -> @location(0) vec4f { return vec4f(i.col.rgb * i.col.a, i.col.a); }
struct SO { @builtin(position) pos: vec4f, @location(0) col: vec4f, @location(1) uv: vec2f, @location(2) kind: f32 };
@vertex fn vsprite(@builtin(vertex_index) vi: u32, @location(0) p: vec3f, @location(1) size: f32, @location(2) c: vec4f, @location(3) kind: f32) -> SO {
  var corners = array<vec2f, 6>(vec2f(-1, -1), vec2f(1, -1), vec2f(1, 1), vec2f(-1, -1), vec2f(1, 1), vec2f(-1, 1));
  let k = corners[vi];
  let cp = proj(p);
  return SO(vec4f(cp.xy + k * size * vec2f(u.cam.x / u.cam.y, u.cam.x), cp.zw), c, k, kind);
}
@fragment fn fsprite(i: SO) -> @location(0) vec4f {
  let r = length(i.uv);
  var a = 0.0;
  if (i.kind < 0.5) { a = 1.0 - smoothstep(0.78, 1.0, r); }
  else if (i.kind < 1.5) { a = (1.0 - smoothstep(0.82, 1.0, r)) * smoothstep(0.5, 0.66, r); }
  else { let d = min(abs(i.uv.x - i.uv.y), abs(i.uv.x + i.uv.y)) * 0.7071; a = (1.0 - smoothstep(0.1, 0.2, d)) * step(r, 1.0); }
  let al = a * i.col.a;
  return vec4f(i.col.rgb * al, al);
}`;

const heroGpu = { on: false };
heroGpu.init = async canvas => {
  const adapter = await navigator.gpu?.requestAdapter();
  if (!adapter) return false;
  const device = await adapter.requestDevice();
  const ctx = canvas.getContext('webgpu'), format = navigator.gpu.getPreferredCanvasFormat();
  ctx.configure({ device, format, alphaMode: 'premultiplied' });
  const module = device.createShaderModule({ code: WGSL });
  const blend = { color: { srcFactor: 'one', dstFactor: 'one-minus-src-alpha' }, alpha: { srcFactor: 'one', dstFactor: 'one-minus-src-alpha' } };
  const target = [{ format, blend }];
  const lines = device.createRenderPipeline({
    layout: 'auto', primitive: { topology: 'line-list' },
    vertex: { module, entryPoint: 'vline', buffers: [{ arrayStride: 28, attributes: [{ shaderLocation: 0, offset: 0, format: 'float32x3' }, { shaderLocation: 1, offset: 12, format: 'float32x4' }] }] },
    fragment: { module, entryPoint: 'fline', targets: target },
  });
  const sprites = device.createRenderPipeline({
    layout: 'auto', primitive: { topology: 'triangle-list' },
    vertex: { module, entryPoint: 'vsprite', buffers: [{ arrayStride: 36, stepMode: 'instance', attributes: [
      { shaderLocation: 0, offset: 0, format: 'float32x3' }, { shaderLocation: 1, offset: 12, format: 'float32' },
      { shaderLocation: 2, offset: 16, format: 'float32x4' }, { shaderLocation: 3, offset: 32, format: 'float32' }] }] },
    fragment: { module, entryPoint: 'fsprite', targets: target },
  });
  const ubuf = device.createBuffer({ size: 32, usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST });
  const groups = [lines, sprites].map(p => device.createBindGroup({ layout: p.getBindGroupLayout(0), entries: [{ binding: 0, resource: { buffer: ubuf } }] }));
  const bufs = { line: null, sprite: null };
  const fit = (key, bytes) => {
    if (bufs[key]?.size >= bytes) return bufs[key];
    bufs[key]?.destroy();
    return (bufs[key] = device.createBuffer({ size: Math.max(bytes, 1 << 16) * 2, usage: GPUBufferUsage.VERTEX | GPUBufferUsage.COPY_DST }));
  };
  heroGpu.frame = ({ W, H, dpr, eyeX, bg, lineData, lineCount, spriteData, spriteCount }) => {
    const w = Math.round(W * dpr), h = Math.round(H * dpr);
    if (canvas.width !== w || canvas.height !== h) { canvas.width = w; canvas.height = h; }
    device.queue.writeBuffer(ubuf, 0, new Float32Array([CAM.f, W / H, CAM.eyeY, CAM.shift, eyeX, 0, 0, 0]));
    const lb = fit('line', lineCount * 28), sb = fit('sprite', spriteCount * 36);
    if (lineCount) device.queue.writeBuffer(lb, 0, lineData, 0, lineCount * 7);
    if (spriteCount) device.queue.writeBuffer(sb, 0, spriteData, 0, spriteCount * 9);
    const enc = device.createCommandEncoder();
    const pass = enc.beginRenderPass({ colorAttachments: [{ view: ctx.getCurrentTexture().createView(), loadOp: 'clear', storeOp: 'store', clearValue: { r: bg[0], g: bg[1], b: bg[2], a: 1 } }] });
    if (lineCount) { pass.setPipeline(lines); pass.setBindGroup(0, groups[0]); pass.setVertexBuffer(0, lb); pass.draw(lineCount); }
    if (spriteCount) { pass.setPipeline(sprites); pass.setBindGroup(0, groups[1]); pass.setVertexBuffer(0, sb); pass.draw(6, spriteCount); }
    pass.end();
    device.queue.submit([enc.finish()]);
  };
  device.lost.then(info => { console.warn('WebGPU device lost, drawing with Canvas 2D:', info.message); heroGpu.on = false; });
  heroGpu.on = true;
  return true;
};
