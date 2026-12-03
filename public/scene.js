'use strict';
/* An endless, asynchronous swarm, drawn twice: on the hero's runway and on the 04 stage.
   hya-main spawns helpers; a helper may fan out one more level (Hya allows two). Messages only go parent <-> child:
   #DM pulses and #announce broadcasts. Every agent keeps its own clock: spawn -> run -> report -> sleep, then it is
   either woken by a follow-up or archived. */
const NAMES = 'ume ran hagi kaede fuji yuri hasu kiku nazuna tsuta botan aoi hiiragi mokuren sumire tampopo yomogi kuzu ashi take matsu hinoki shion sazanka renge tsutsuji satsuki rindou karin sakaki mitsuba nadeshiko ayame keshi zakuro kuri yuzu kiri nashi biwa momo ajisai suzuran kikyo tsubaki sakura momiji'.split(' ');

function createSwarm({ maxL1, maxKids, busyL1, pace = 2.8, onEvent = () => {} }) {
  const main = { lvl: 0, nm: 'hya-main', short: 'hya-main', state: 'run', t: 0, kids: [], slot: 0, drift: 0 };
  const sw = { main, all: [main], msgs: [], rings: [], clock: 0, events: 0, handoffs: 0 };
  const emit = (type, a) => { sw.events++; onEvent(type, a, sw.clock); };
  const live = a => a.state !== 'gone';
  function spawn(parent) {
    const lvl = parent.lvl + 1, used = new Set(parent.kids.map(k => k.slot));
    const slot = [...Array(lvl === 1 ? maxL1 : maxKids).keys()].find(i => !used.has(i));
    if (slot === undefined) return;
    const role = pick(lvl === 1 ? ['hya-task', 'hya-task', 'hya-scout', 'hya-reviewer'] : ['hya-scout', 'hya-task', 'hya-reviewer']);
    const nm = pick(NAMES);
    const a = {
      lvl, parent, slot, role, nm, short: lvl === 1 ? nm : `${parent.nm}/${nm}`, name: `${lvl === 1 ? 'main' : `main/${parent.role}-${parent.nm}`}/${role}-${nm}`,
      state: 'spawn', t: 0, kids: [], work: lvl === 1 ? rnd(10, 26) : rnd(3, 12), fan: lvl === 1 && Math.random() < .92 ? Math.floor(rnd(7, maxKids + 1)) : 0,
      fanned: 0, per: rnd(.5, 1.6), ttl: lvl === 1 ? rnd(3, 6) : rnd(2, 5), drift: 0,
    };
    parent.kids.push(a); sw.all.push(a);
    sw.msgs.push({ from: parent, to: a, t: 0, dur: .45, kind: 'dm' });
    emit('spawned', a);
  }
  const say = (from, to, kind = 'dm') => sw.msgs.push({ from, to, t: 0, dur: kind === 'report' ? .7 : rnd(.4, .8), kind });
  sw.step = dt => {
    dt *= pace; sw.clock += dt;
    const l1 = main.kids.filter(live), busy = l1.filter(a => a.state === 'run' || a.state === 'spawn').length;
    if (busy < busyL1 && Math.random() < dt * (busy < 4 ? 4 : 1.5)) spawn(main);
    if (Math.random() < dt * .06 && l1.length) { sw.rings.push({ a: main, t: 0 }); l1.forEach(k => k.state === 'run' && say(main, k)); emit('announce', main); }
    for (const a of sw.all) {
      if (a === main) continue;
      a.t += dt;
      const p = a.parent;
      if (a.state === 'spawn' && a.t > .5) { a.state = 'run'; a.t = 0; }
      else if (a.state === 'run') {
        if (a.fan && a.kids.filter(k => k.state === 'run' || k.state === 'spawn').length < a.fan && a.t > .6 && a.t < a.work - 2 && Math.random() < dt * 2.2) {
          if (!a.fanned) { sw.rings.push({ a, t: 0 }); emit('announce', a); }
          a.fanned++; spawn(a);
        }
        if (Math.random() < dt * a.per * .5) say(p, a);
        if (Math.random() < dt * a.per * .3) say(a, p);
        if (a.t > a.work && a.kids.every(k => k.state !== 'run' && k.state !== 'spawn')) { a.state = 'report'; a.t = 0; say(a, p, 'report'); sw.handoffs++; emit('reported', a); }
      } else if (a.state === 'report' && a.t > .7) { a.state = 'sleep'; a.t = 0; emit('asleep', a); }
      else if (a.state === 'sleep') {
        a.drift += dt;
        if (p.state === 'run' && Math.random() < dt * .1) { a.state = 'run'; a.t = 0; a.work = rnd(2, 8); say(p, a); emit('woke', a); }
        else if (a.t > a.ttl && a.kids.length === 0) { a.state = 'gone'; a.t = 0; emit('archived', a); }
      } else if (a.state === 'gone' && a.t > .9) a.dead = true;
      if (a.state !== 'sleep') a.drift = Math.max(0, a.drift - dt * 3); // a woken agent catches up
    }
    for (const a of sw.all) if (a.dead) a.parent.kids = a.parent.kids.filter(k => k !== a);
    sw.all = sw.all.filter(a => !a.dead);
    sw.msgs = sw.msgs.filter(m => (m.t += dt) < m.dur && !m.from.dead && !m.to.dead);
    sw.rings = sw.rings.filter(r => (r.t += dt) < 1.2);
  };
  sw.count = s => sw.all.filter(a => a.state === s).length;
  return sw;
}

/* ---------- hero: a 3D scene, the swarm on a floor that runs to the horizon. Every spawn is delivered along an
   arc from its parent and lands on the floor. Geometry is built once per frame in world space (x right, y up,
   z away); gpu.js draws it with WebGPU, or the same camera projects it onto Canvas 2D. ---------- */
const heroLabels = [];
let heroT = -99; // the hero's clock; spawns before the first frame have already landed
let heroDist = 0; // how far hya-main has travelled toward the horizon; the floor scrolls by it
const heroSw = createSwarm({
  maxL1: 30, maxKids: 14, busyL1: 29,
  onEvent: (type, a) => {
    if (type === 'spawned') a.born = heroT;
    if (!['spawned', 'reported', 'woke', 'archived'].includes(type) || heroLabels.length > 7 || (a.lvl === 2 && Math.random() < .7)) return;
    heroLabels.push({ a, text: { spawned: `+ ${a.role.slice(4)}-${a.nm}`, reported: `✓ ${a.nm} reported`, woke: `↺ ${a.nm} woke`, archived: `× ${a.nm} archived` }[type], type, t: 0 });
  },
});
for (let i = 0; i < 700; i++) heroSw.step(1 / 20); // the hero opens on a swarm already at work
const FLY = .75; // seconds a spawn takes to land
const bez3 = (p0, q, p1, u) => p0.map((v, k) => (1 - u) ** 2 * v + 2 * (1 - u) * u * q[k] + u * u * p1[k]);
const geo = { lines: new Float32Array(7 * 20000), sprites: new Float32Array(9 * 2000), nl: 0, ns: 0, labels: [], sprList: [] };
const seg = (a, b, col, al) => { // one line segment, two vertices; invisible ones cost nothing
  if (al < .004 || geo.nl + 2 > 20000) return;
  const L = geo.lines, o = geo.nl * 7;
  L.set([a[0], a[1], a[2], col[0] / 255, col[1] / 255, col[2] / 255, al, b[0], b[1], b[2], col[0] / 255, col[1] / 255, col[2] / 255, al], o);
  geo.nl += 2;
};
const poly = (pts, col, al) => { for (let k = 1; k < pts.length; k++) seg(pts[k - 1], pts[k], col, al); };
const dot = (p, size, col, al, kind = 0) => al >= .004 && geo.sprList.push([p, size, col, al, kind]);
function buildHero(t, c, G3, G4) { // how far the intro has brought in Hya's helpers (G3) and their teams (G4); 1 after it
  geo.nl = 0; geo.sprList = []; geo.labels = [];
  // the floor: rails to the vanishing point, rows that run toward it, and the horizon
  for (let X = -40; X <= 40; X += 2) seg([X, 0, 1.4], [X, 0, 400], c.acc, X ? .09 : .2);
  const frac = heroDist % 2;
  for (let k = 1; k < 60; k++) { const z = k * 2 - frac; if (z > 1.4) seg([-400, 0, z], [400, 0, z], c.acc, Math.min(.18, 1.1 / z)); }
  seg([-4000, 0, 3000], [4000, 0, 3000], c.acc, .45);
  // the long horizon: the task runs down the central axis ahead of hya-main; behind it, the track it took, every
  // step on it checked. In the intro that track is the lone agent's swerve until it is pulled onto the axis.
  for (let z = 10.5 - heroDist % 3; z < 120; z += 3) seg([0, .01, z], [0, .01, z + 1.5], c.acc, .4);
  const span = intro.on ? Math.min(intro.t, 2.6) : 2.6, trackCol = c.err.map((v, j) => v + (c.acc[j] - v) * fix(0));
  for (let L = .05; L <= span; L += .05) seg(track(L - .05), track(L), trackCol, .8 * (1 - L / 2.7));
  for (let k = 0; k < 6; k++) {
    const L = (.8 + k * 1.6 + heroDist % 1.6) / RUN;
    if (L < span) dot(track(L), .04, c.ok, clamp(fix(1) * 7 - k, 0, 1) * .8 * (1 - L / 2.7), 1);
  }
  // the swarm
  const place = new Map(), at = a => {
    if (place.has(a)) return place.get(a);
    let p;
    if (!a.lvl) p = [laneX(intro.t), .02, 9.5];
    else if (a.lvl === 1) { const ang = a.slot / 30 * Math.PI * 2 + t * .04; p = [at(a.parent)[0] + Math.cos(ang) * 3.9, .02, 9.5 + Math.sin(ang) * 2.3]; }
    else { const pp = at(a.parent), ang = a.slot / 14 * Math.PI * 2 + t * .12 + a.parent.slot, r = .18 + .4 * (a.slot % 2 ? .65 : 1); p = [pp[0] + Math.cos(ang) * r, .02, pp[2] + Math.sin(ang) * r * .8]; }
    place.set(a, p); return p;
  };
  const arc = a => {
    const p0 = at(a.parent), p1 = at(a), lift = a.lvl === 1 ? .9 : .15 + Math.hypot(p1[0] - p0[0], p1[2] - p0[2]) * .45;
    return [p0, [(p0[0] + p1[0]) / 2, lift, (p0[2] + p1[2]) / 2], p1];
  };
  const age = a => (a.born === undefined ? 9 : t - a.born);
  const rev = a => (a.lvl ? clamp((a.lvl === 1 ? G3 : G4) * 1.8 - .8 * (a.lvl === 1 ? a.slot : a.parent.slot) / 30, 0, 1) : 1);
  const col = a => ({ run: c.acc, spawn: c.acc, report: c.ok, sleep: c.warn, gone: c.warn })[a.state];
  const fadeOf = a => (a.state === 'gone' ? Math.max(0, 1 - a.t / .9) : 1);
  for (const a of heroSw.all) { // arcs, drawn only as far as a spawn has flown
    if (!a.parent || !rev(a)) continue;
    const [p0, q, p1] = arc(a), u = Math.min(1, age(a) / FLY), dim = a.state === 'sleep' || a.state === 'gone' ? .35 : 1;
    const pts = []; for (let k = 0; k <= 12; k++) pts.push(bez3(p0, q, p1, u * k / 12));
    poly(pts, col(a), (a.lvl === 1 ? .38 : .2) * dim * fadeOf(a) * rev(a));
    if (u < 1) { const head = bez3(p0, q, p1, u); dot(head, a.lvl === 1 ? .045 : .03, c.acc, rev(a)); } // the spawn in flight
  }
  for (const r of heroSw.rings) { // #announce: a ring on the floor around the parent
    const p = at(r.a), k = r.t / 1.2, rr = .15 + k * (r.a.lvl ? 1.1 : 5), pts = [];
    for (let s = 0; s <= 40; s++) pts.push([p[0] + Math.cos(s / 40 * Math.PI * 2) * rr, .01, p[2] + Math.sin(s / 40 * Math.PI * 2) * rr]);
    poly(pts, c.acc, .5 * (1 - k) * G4);
  }
  for (const m of heroSw.msgs) { // #DM down, reports up, along the same arcs
    const child = m.to.parent === m.from ? m.to : m.from;
    if (!child.parent || age(child) < FLY) continue;
    const [p0, q, p1] = arc(child), u = m.t / m.dur;
    dot(bez3(p0, q, p1, child === m.to ? u : 1 - u), m.kind === 'report' ? .03 : .018, m.kind === 'report' ? c.ok : c.acc, rev(child));
  }
  for (const a of heroSw.all) {
    if (a.parent && age(a) < FLY) continue;
    const p = at(a), land = age(a) - FLY, f = fadeOf(a) * rev(a), size = [.09, .042, .024][a.lvl];
    if (a.parent && land < .4) dot(p, size * (1.5 + land * 5), c.acc, .8 * (1 - land / .4) * rev(a), 1); // the landing
    dot(p, a.state === 'gone' ? size * (1 + a.t) : size, a.lvl ? col(a) : c.err.map((v, k) => v + (c.ink[k] - v) * G3), f, a.state === 'sleep' ? 1 : a.state === 'gone' ? 2 : 0);
    if (a.lvl === 1 && p[2] < 7.6) geo.labels.push([p, `${a.role.slice(4)}·${a.nm}`, c.ink, .55 * rev(a), -14]);
  }
  for (const l of heroLabels) if (!l.a.parent || age(l.a) >= FLY) {
    const k = l.t / 2.2;
    geo.labels.push([at(l.a), l.text, { spawned: c.acc, woke: c.acc, reported: c.ok, archived: c.warn }[l.type], .9 * (1 - k) * Math.min(1, l.t * 4) * G4, -16 - k * 22]);
  }
  geo.labels.push([at(heroSw.main), `hya-main · ${heroSw.all.length} agents · ${heroSw.count('run') + 1} running · ${heroSw.events.toLocaleString('en')} events`, c.ink, .92 * G4, -22, '500 12px']);
  if (intro.on) buildIntro(t, c, at(heroSw.main));
  // sprites back to front
  geo.sprList.sort((a, b) => b[0][2] - a[0][2]);
  geo.ns = Math.min(geo.sprList.length, 2000);
  for (let k = 0; k < geo.ns; k++) { const [p, size, cl, al, kind] = geo.sprList[k]; geo.sprites.set([p[0], p[1], p[2], size, cl[0] / 255, cl[1] / 255, cl[2] / 255, al, kind], k * 9); }
}
/* The intro's lone agent fails three ways, one after another: on its long task it swerves all over the floor instead
   of keeping to the central axis, an ultrafast model floods it with output it cannot keep up with, and its subagents
   fork without bound while tokens, CPU and RAM run away. Then Hya's traits fix them, last failure first, each with
   its rewritten slogan word: modular and work in swarm (the chaos is collected and hya-main's helpers and their teams
   take their places; buildHero draws those), verified (the backlog is absorbed and every step taken is checked), and
   built for the long horizon (the track is pulled onto the axis, which buildHero keeps after the intro). Traits are
   indexed in slogan order: 0 long horizon, 1 verified, 2 modular, 3 swarm. fail(k) is how far failure k has
   escalated, fix(k) how far trait k has arrived. Counts are capped so the Canvas 2D fallback keeps its frame rate. */
const fail = k => clamp((intro.t - intro.fails[k]) / [1.4, 1.4, .8][k], 0, 1);
const fix = (k, at = intro.t) => (x => x * x * (3 - 2 * x))(intro.on ? clamp((at - intro.swap - intro.fixes[k]) / .55, 0, 1) : 1);
const RUN = 3; // the intro's travel speed, floor units a second; the track behind hya-main is laid out at it
const swerve = at => { // how far off the axis the lone agent is at time `at`; it grows with the drift
  const a = clamp((at - intro.fails[0]) / 1.4, 0, 1);
  return a * a * 1.8 + a * (Math.sin(at * 2.1) * 1.1 + Math.sin(at * 5.3 + 1) * .5 + Math.sin(at * 11 + 2) * .2);
};
const laneX = at => swerve(at) * (1 - fix(0, at)); // where the agent is; built for the long horizon pulls it onto the axis
const track = L => [intro.on ? swerve(intro.t - L) * (1 - fix(0)) : 0, .02, 9.5 - L * RUN]; // where it was L seconds ago
function buildIntro(t, c, M) {
  const [q1, q2, q3] = [0, 1, 2].map(fail), [F1, F2, F3] = [0, 1, 2].map(k => fix(k));
  const tick = Math.floor(t * 14), jit = (i, k) => hash(i + tick * 7.3, k) - .5; // the strained host
  if (q1 > .15) geo.labels.push([track(.6), F1 < .5 ? '✗ off course' : '✓ on the axis', F1 < .5 ? c.err : c.acc, .95, -10]);
  if (F2 > .3 && F1 < .5) geo.labels.push([track(1.4), '✓ every step verified', c.ok, .95 * Math.min(1, F2 * 2), -10]);
  // flooded: model output races in along the floor faster than the agent reads it, and piles up around it
  const B2 = 1 - F2;
  if (q2) for (let i = 0; i < 16 + q2 * 50; i++) { const u = ((hash(i, 7) + t * 2.6) % 1) ** 3; dot([M[0] + .9 + (hash(i, 8) - .5) * .5 * u, .03, M[2] + (1 - u) * 150], .025, c.warn, .9 * B2); }
  for (let j = 0, n = q2 * 140; j < n; j++) {
    const r = (.14 + .6 * Math.sqrt(j / 140)) * B2, a = j * 2.39996;
    dot([M[0] + Math.cos(a) * r * 1.3 + jit(j, 1) * .04 * B2, .02 + hash(j, 9) * q2 * .2 * B2, M[2] + Math.sin(a) * r], .024, c.warn, .75 * Math.min(1, B2 * 2));
  }
  // subagent chaos: every subagent forks two more, scattered anywhere, never collected; modular pulls them back in
  const B3 = 1 - F3, N = Math.min(255, Math.floor(2 ** (q3 * 8))), P = i => (i ? [(hash(i, 3) - .5) * 30 * B3, .02, M[2] + (hash(i, 4) ** .7 * 34 - 2) * B3] : M);
  for (let i = 1; i < N && B3; i++) {
    const a = P((i - 1) >> 1), b = P(i), mid = [(a[0] + b[0]) / 2, (.4 + hash(i, 5) * 2.5) * B3, (a[2] + b[2]) / 2], pts = [];
    for (let k = 0; k <= 4; k++) pts.push(bez3(a, mid, b, k / 4));
    poly(pts, c.err, .22 * B3);
    dot([b[0] + jit(i, 2) * .12 * B3, .02, b[2] + jit(i, 3) * .12 * B3], .035, hash(i, 6) < .3 ? c.warn : c.err, .9 * B3, hash(i, 6) < .12 ? 2 : 0);
  }
  const tok = 2e4 + q1 * 4e5 + q2 * 3e6 + q3 ** 3 * 4.5e7, load = Math.min(1, q2 * .35 * B2 + q3 * B3);
  geo.labels.push([M, `solo-agent · ${Math.round((N - 1) * B3)} subagents · ${tok >= 1e6 ? `${(tok / 1e6).toFixed(1)}M` : `${Math.round(tok / 1e3)}k`} tokens`, c.err, .95 * B3, -62, '500 12px']);
  geo.labels.push([M, `CPU ${Math.round(12 + load * 88)}% · RAM ${(1.4 + load * load * 61).toFixed(1)} GB · ${load > .9 ? 'host not responding' : `${Math.round(q2 * B2 * 4.8e4).toLocaleString('en')} tok/s backlog`}`, c.err, .95 * B3, -46, '500 12px']);
}
const project = (p, W, H, eyeX) => [((p[0] - eyeX) * CAM.f / (W / H) / p[2] + 1) / 2 * W, (1 - (CAM.f * (p[1] - CAM.eyeY) / p[2] + CAM.shift)) / 2 * H];
heroLayer.draw = (g, s, c) => {
  const q = fail(2) * (1 - fix(2)) * (1 - .8 * fix(0)); // the overloaded host shakes the camera; calmer once on the axis
  const { W, H, t } = s, dt = Math.min(.05, Math.max(0, t - heroT)), eyeX = q * q * (hash(Math.floor(t * 20), 1) - .5) * .5;
  heroT = t;
  heroDist += dt * (.9 + (RUN - .9) * (1 - fix(0)));
  heroSw.step(dt);
  for (const l of heroLabels) l.t += dt;
  for (let i = heroLabels.length - 1; i >= 0; i--) if (heroLabels[i].t > 2.2 || heroLabels[i].a.dead) heroLabels.splice(i, 1);
  buildHero(t, c, fix(2), fix(3));
  g.clearRect(0, 0, W, H);
  if (heroGpu.on) heroGpu.frame({ W, H, dpr: Math.min(devicePixelRatio || 1, 2), eyeX, bg: c.bg.map(v => v / 255), lineData: geo.lines, lineCount: geo.nl, spriteData: geo.sprites, spriteCount: geo.ns });
  else { // Canvas 2D: the same geometry through the same camera
    const L = geo.lines;
    g.lineWidth = 1;
    for (let k = 0; k < geo.nl; k += 2) {
      const o = k * 7, a = [L[o], L[o + 1], L[o + 2]], b = [L[o + 7], L[o + 8], L[o + 9]];
      if (a[2] < .2 || b[2] < .2) continue;
      const [ax, ay] = project(a, W, H, eyeX), [bx, by] = project(b, W, H, eyeX);
      g.strokeStyle = `rgba(${L[o + 3] * 255},${L[o + 4] * 255},${L[o + 5] * 255},${L[o + 6]})`;
      g.beginPath(); g.moveTo(ax, ay); g.lineTo(bx, by); g.stroke();
    }
    const px = H / 2 * CAM.f;
    for (let k = 0; k < geo.ns; k++) {
      const [p, size, cl, al, kind] = geo.sprList[k], [x, y] = project(p, W, H, eyeX), r = size * px / p[2];
      g.fillStyle = g.strokeStyle = rgba(cl, al); g.beginPath();
      if (kind === 2) { g.moveTo(x - r * .7, y - r * .7); g.lineTo(x + r * .7, y + r * .7); g.moveTo(x + r * .7, y - r * .7); g.lineTo(x - r * .7, y + r * .7); g.stroke(); }
      else { g.arc(x, y, Math.max(.8, kind ? r * .82 : r), 0, 7); kind ? g.stroke() : g.fill(); }
    }
  }
  // flat decoration and text, over either renderer
  const [hx, hy] = project([0, 0, 3000], W, H, eyeX);
  g.lineWidth = 1;
  for (const r of [.16, .3, .46]) { g.strokeStyle = rgba(c.acc, .12); g.beginPath(); g.arc(hx, hy, H * r, Math.PI, 0); g.stroke(); }
  g.textAlign = 'center';
  for (const [p, text, cl, al, dy, font = '500 10.5px'] of geo.labels) {
    const [x, y] = project(p, W, H, eyeX);
    g.font = `${font} "JetBrains Mono", monospace`; g.fillStyle = rgba(cl, al); g.fillText(text, x, y + dy);
  }
  g.textAlign = 'start';
};
heroGpu.init($('#runway-gpu'))
  .catch(e => console.warn('WebGPU unavailable, drawing with Canvas 2D:', e))
  .then(ok => { if (!ok) $('#runway-gpu').remove(); });

/* ---------- 04 · the swarm stage, its /subagents panel and its activity feed ---------- */
const feedLog = [];
const stageSw = createSwarm({ maxL1: 12, maxKids: 11, busyL1: 12, onEvent: (type, a, t) => { if (type !== 'announce') feedLog.unshift([t, a, type]); feedLog.length = Math.min(feedLog.length, 6); } });
const clockOf = t => { const s = Math.floor(t * 20); return `+${String(Math.floor(s / 3600)).padStart(2, '0')}:${String(Math.floor(s / 60) % 60).padStart(2, '0')}:${String(s % 60).padStart(2, '0')}`; };
let panelT = 0;
function swarmPanel() {
  const sw = stageSw, l1 = sw.main.kids;
  $('#sw-total').textContent = sw.all.length; $('#sw-run').textContent = sw.count('run') + 1; $('#sw-sleep').textContent = sw.count('sleep'); $('#sw-hand').textContent = sw.handoffs;
  $('#sw-conc').textContent = `${sw.count('run') + 1} streaming`;
  const cls = { run: 'run', spawn: 'run', report: 'done', sleep: 'sleep', gone: '' };
  const rows = [...l1].sort((a, b) => a.slot - b.slot).slice(0, 6); // always six rows, so the panel never resizes
  $('#teams').innerHTML = rows.map(a => `<li class="${feedLog[0]?.[1] === a || feedLog[0]?.[1].parent === a ? 'cur' : ''}"><span class="nm">${a.name}</span><span class="tk ${cls[a.state] === 'run' ? 'ac' : 'mu'}">${{ run: 'running', spawn: 'spawning', report: 'reporting', sleep: 'asleep', gone: 'archived' }[a.state]} · ${a.kids.length} helpers</span><span class="dots">${a.kids.map(k => `<i class="${cls[k.state]}"></i>`).join('')}</span></li>`).join('')
    + '<li class="empty"><span class="nm">&nbsp;</span><span class="tk">&nbsp;</span><span class="dots"></span></li>'.repeat(6 - rows.length);
  $('#feed-clock').textContent = clockOf(sw.clock);
  const tone = { spawned: 'ac', woke: 'ac', reported: 'ok', asleep: 'wa', archived: 'mu' };
  $('#feed').innerHTML = feedLog.map(([t, a, ev]) => `<li><time>${clockOf(t)}</time><span>${a.short}</span><span class="${tone[ev]}">${ev}</span></li>`).join('')
    + '<li class="empty"><time>&nbsp;</time><span></span><span></span></li>'.repeat(6 - feedLog.length);
}
const stageCv = $('#swarmcv'), sg = stageCv.getContext('2d');
let SW = 0, SH = 0;
new ResizeObserver(() => { const d = Math.min(devicePixelRatio || 1, 2); SW = stageCv.clientWidth; SH = stageCv.clientHeight; stageCv.width = SW * d; stageCv.height = SH * d; sg.setTransform(d, 0, 0, d, 0, 0); drawStage(); }).observe(stageCv);
function drawStage() {
  const g = sg, c = pal(), sw = stageSw, W = SW, H = SH;
  g.clearRect(0, 0, W, H);
  const cx = W / 2, cy = H * .46, m = Math.min(W / 1.3, H), R1 = m * .2, R2 = m * .41;
  const home = a => {
    if (!a.lvl) return [cx, cy];
    const base = -Math.PI / 2 + (a.lvl === 1 ? a.slot : a.parent.slot) * Math.PI / 6;
    if (a.lvl === 1) return [cx + Math.cos(base) * R1 * 1.3, cy + Math.sin(base) * R1];
    const ang = base + (a.slot - 5) * (Math.PI / 6 * .9 / 10), r = R2 * (.74 + (a.slot % 3) * .13);
    return [cx + Math.cos(ang) * r * 1.3, cy + Math.sin(ang) * r];
  };
  const posOf = a => {
    const [hx, hy] = home(a);
    if (a.state !== 'spawn') return [hx, hy];
    const [px, py] = posOf(a.parent), f = 1 - (1 - Math.min(1, a.t / .5)) ** 3;
    return [px + (hx - px) * f, py + (hy - py) * f];
  };
  const col = a => ({ run: c.acc, spawn: c.acc, report: c.ok, sleep: c.warn, gone: c.warn })[a.state];
  g.lineWidth = 1;
  for (const a of sw.all) if (a.parent) {
    const [ax, ay] = posOf(a.parent), [bx, by] = posOf(a);
    g.strokeStyle = rgba(c.acc, a.state === 'sleep' || a.state === 'gone' ? .08 : .22); g.beginPath(); g.moveTo(ax, ay); g.lineTo(bx, by); g.stroke();
  }
  for (const r of sw.rings) {
    const [x, y] = posOf(r.a), k = r.t / 1.2, rr = (r.a.lvl ? (R2 - R1) * 1.1 : R1 * 1.3) * k;
    g.strokeStyle = rgba(c.acc, .5 * (1 - k)); g.lineWidth = 1.2; g.beginPath(); g.ellipse(x, y, rr * 1.3, rr, 0, 0, 7); g.stroke();
  }
  for (const msg of sw.msgs) {
    const [ax, ay] = posOf(msg.from), [bx, by] = posOf(msg.to), u = msg.t / msg.dur;
    g.fillStyle = rgba(msg.kind === 'report' ? c.ok : c.acc, .95); g.beginPath(); g.arc(ax + (bx - ax) * u, ay + (by - ay) * u, msg.kind === 'report' ? 3.5 : 2, 0, 7); g.fill();
  }
  g.textAlign = 'center';
  for (const a of [...sw.all].reverse()) {
    const [x, y] = posOf(a), cl = col(a), r = [10, 5.2, 2.8][a.lvl], al = a.state === 'gone' ? 1 - a.t / .9 : 1;
    g.globalAlpha = al;
    if (a.state === 'run' && a.lvl) { const k = (sw.clock * a.per) % 1; g.strokeStyle = rgba(cl, .45 * (1 - k)); g.lineWidth = 1; g.beginPath(); g.arc(x, y, r * (1.5 + 2.5 * k), 0, 7); g.stroke(); }
    g.lineWidth = 1.2;
    if (a.state === 'gone') { const q = r * (1 + a.t); g.strokeStyle = rgba(cl, .9); g.beginPath(); g.moveTo(x - q, y - q); g.lineTo(x + q, y + q); g.moveTo(x + q, y - q); g.lineTo(x - q, y + q); g.stroke(); }
    else if (a.state === 'sleep') { g.strokeStyle = rgba(cl, .9); g.beginPath(); g.arc(x, y, r, 0, 7); g.stroke(); }
    else { g.fillStyle = rgba(a.lvl ? cl : c.ink, 1); g.beginPath(); g.arc(x, y, r, 0, 7); g.fill(); }
    if (a.lvl === 0) { g.font = '600 12px "JetBrains Mono", monospace'; g.fillStyle = rgba(c.ink, .95); g.fillText('hya-main', x, y + 28); }
    if (a.lvl === 1) { g.font = '500 10.5px "JetBrains Mono", monospace'; g.fillStyle = rgba(c.ink, .85); g.fillText(`${a.role.slice(4)}·${a.nm}`, x, y - 13); }
    g.globalAlpha = 1;
  }
  g.textAlign = 'start';
}
live($('#swarm'), dt => {
  stageSw.step(dt); drawStage();
  if ((panelT -= dt) <= 0) { panelT = .25; swarmPanel(); }
});
new MutationObserver(drawStage).observe(root, { attributes: true, attributeFilter: ['data-theme'] });
swarmPanel();
