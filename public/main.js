'use strict';
const root = document.documentElement;
const $ = (s, el = document) => el.querySelector(s);
const $$ = (s, el = document) => [...el.querySelectorAll(s)];
const reduce = matchMedia('(prefers-reduced-motion: reduce)').matches;
const motion = { paused: reduce };
const isDark = () => root.dataset.theme ? root.dataset.theme === 'dark' : matchMedia('(prefers-color-scheme: dark)').matches;
const pal = () => isDark()
  ? { acc: [115, 200, 239], acc2: [41, 148, 194], ok: [121, 201, 192], warn: [232, 183, 91], err: [240, 138, 138], ink: [232, 237, 243], bg: [7, 11, 18] }
  : { acc: [11, 111, 148], acc2: [41, 148, 194], ok: [33, 110, 104], warn: [147, 96, 11], err: [163, 58, 58], ink: [18, 28, 41], bg: [244, 246, 249] };
const rgba = (c, a) => `rgba(${c[0]},${c[1]},${c[2]},${a})`;
const clamp = (v, a, b) => Math.min(b, Math.max(a, v));
const rnd = (a, b) => a + Math.random() * (b - a);
const pick = a => a[Math.floor(Math.random() * a.length)];
const hash = (a, b) => { const s = Math.sin(a * 127.1 + b * 311.7) * 43758.5453; return s - Math.floor(s); };

/* ---------- chrome: language, theme, nav, install, copy, pause ---------- */
$('#lang').addEventListener('click', () => {
  const l = root.dataset.lang === 'en' ? 'zh' : 'en';
  root.dataset.lang = l; root.lang = l === 'zh' ? 'zh-CN' : 'en'; localStorage.setItem('hya:lang', l);
});
$('#theme').addEventListener('click', () => {
  const t = isDark() ? 'light' : 'dark';
  root.dataset.theme = t; localStorage.setItem('hya:theme', t);
});
const nav = $('.nav');
addEventListener('scroll', () => nav.classList.toggle('scrolled', scrollY > 40), { passive: true });

for (const box of $$('[data-tabs]')) {
  const tabs = $$('[role=tab]', box), panels = $$('[data-panel]', box);
  tabs.forEach(t => t.addEventListener('click', () => {
    tabs.forEach(x => x.setAttribute('aria-selected', x === t));
    panels.forEach(p => (p.hidden = p.dataset.panel !== t.dataset.tab));
  }));
}
for (const b of $$('[data-copy]')) b.addEventListener('click', async () => {
  const code = $$('code', b.parentElement).find(c => !c.hidden);
  await navigator.clipboard.writeText(code.textContent);
  const old = b.innerHTML; b.textContent = root.dataset.lang === 'en' ? 'Copied' : '已复制';
  setTimeout(() => (b.innerHTML = old), 1500);
});
const pauseBtn = $('#pause');
pauseBtn.addEventListener('click', () => {
  motion.paused = !motion.paused; pauseBtn.setAttribute('aria-pressed', motion.paused);
  pauseBtn.innerHTML = motion.paused ? '<span data-zh>播放动效</span><span data-en>Play motion</span>' : '<span data-zh>暂停动效</span><span data-en>Pause motion</span>';
  if (!motion.paused) loops.forEach(l => l.kick());
});

/* a canvas loop that sleeps off-screen and while paused */
const loops = [];
function canvasLoop(cv, draw) {
  const g = cv.getContext('2d');
  const s = { W: 0, H: 0, t: 0, visible: true, running: false };
  const size = () => {
    const d = Math.min(devicePixelRatio || 1, 2);
    s.W = cv.clientWidth; s.H = cv.clientHeight; cv.width = s.W * d; cv.height = s.H * d; g.setTransform(d, 0, 0, d, 0, 0);
    draw(g, s, pal());
  };
  let last = 0;
  const tick = now => {
    if (motion.paused || !s.visible) { s.running = false; return; }
    s.t += Math.min(.05, (now - (last || now)) / 1000); last = now;
    draw(g, s, pal()); requestAnimationFrame(tick);
  };
  const kick = () => { if (!s.running && !motion.paused && s.visible) { s.running = true; last = 0; requestAnimationFrame(tick); } };
  new ResizeObserver(size).observe(cv);
  new IntersectionObserver(([e]) => { s.visible = e.isIntersecting; kick(); }).observe(cv);
  new MutationObserver(() => draw(g, s, pal())).observe(root, { attributes: true, attributeFilter: ['data-theme'] });
  loops.push({ kick });
  return s;
}

// An endless loop for a section: it starts the first time the section is half on screen,
// then steps while the section is visible and motion is not paused.
function live(el, step) {
  const s = { visible: false, started: false, running: false, last: 0 };
  const tick = now => {
    if (motion.paused || !s.visible) { s.running = false; return; }
    step(Math.min(.05, (now - (s.last || now)) / 1000)); s.last = now;
    requestAnimationFrame(tick);
  };
  const kick = () => { if (s.started && !s.running && !motion.paused && s.visible) { s.running = true; s.last = 0; requestAnimationFrame(tick); } };
  new IntersectionObserver(([e]) => { s.visible = e.isIntersecting; if (s.visible) s.started = true; kick(); }, { threshold: .5 }).observe(el);
  loops.push({ kick });
  if (reduce) for (let i = 0; i < 60; i++) step(.5); // a settled still for reduced motion
}
const heroLayer = {}; // scene.js draws the swarm on the runway

/* ---------- intro: a lone agent fails on the runway, then the slogan and the scene are rewritten into Hya's.
   Failure k starts at fails[k] and lights its slogan word (.rw[data-fail]); fails[3] lights "burn" alone, and the
   failed scene holds until swap so it is seen. From swap on, rewritten word k (--d) and
   Hya's trait k on the runway (scene.js fix) arrive at swap + fixes[k]: subagents first, then steps, then drift. It starts on the first frame after load (a background
   tab waits until it is shown); the install appears at the end. The head script sets data-intro only without
   reduced motion. ---------- */
const intro = { on: !!root.dataset.intro, t: 0, fails: [.3, 1, 1.7, 2.3], swap: 3.1, fixes: [1.35, .9, 0, .45], end: 5 };
if (intro.on) {
  const words = $$('.rw');
  words.forEach((w, k) => w.style.setProperty('--d', `${intro.fixes[k]}s`));
  const end = () => { intro.on = false; intro.t = intro.end; delete root.dataset.intro; };
  $('#skip-intro').addEventListener('click', () => { end(); $('.install [aria-selected="true"]').focus(); });
  addEventListener('load', () => requestAnimationFrame(t0 => {
    const step = now => {
      if (!intro.on) return;
      intro.t = (now - t0) / 1000;
      for (const w of words) w.classList.toggle('lit', intro.t >= intro.fails[w.dataset.fail]);
      if (intro.t >= intro.swap) root.dataset.intro = 'run';
      if (intro.t >= intro.end) end(); else requestAnimationFrame(step);
    };
    step(t0);
  }), { once: true });
}

/* ---------- hero: a 3D floor with the swarm on it (scene.js builds it, gpu.js draws it) ---------- */
const heroState = canvasLoop($('#runway'), (g, s, c) => heroLayer.draw?.(g, s, c));
if (reduce) heroState.t = 3.2;

/* ---------- 01 · long horizon: an endless session. m grows and is compacted, g carries through, w ticks outside ---------- */
const todoNames = ['Pull Q3 feedback', 'Group recurring issues', 'Save summary counts', 'Cross-check edge cases', 'Isolate proration credits', 'Tag SSO clock-skew retries', 'Draft findings', 'Link tickets to root causes', 'Estimate impact', 'Review with billing notes', 'Write action list', 'Publish report'];
const hz = { steps: $$('#horizon .steps li'), rows: $$('#horizon .parts li') };
const sess = { N: 800, buf: [], files: [], marks: [], n: 0, acc: 0, rate: .6, st: 0, sl: 4, pr: 3.5, todos: 6, done: 0, secs: 0, events: 0, shakes: 0, spilled: 0, wfiles: 0 };
hz.steps.forEach(li => li.classList.add('on'));
function flash(els) { for (const el of els) { el.classList.remove('flash'); void el.offsetWidth; el.classList.add('flash'); } }
function sessionStep(dt) {
  const S = sess;
  S.secs += dt * 300; S.events += dt * (90 + Math.random() * 120); S.acc += dt;
  while (S.acc > 1 / 70) { // one sample per 1/70 s
    S.acc -= 1 / 70; S.n++;
    S.rate = clamp(S.rate + (Math.random() - .5) * .08, .15, 1.3);
    S.sl += S.rate * Math.random() * 1.3;
    if (Math.random() < .004) S.pr = Math.min(6, S.pr + .4); // a new prompt
    if (Math.random() < .012) { if (S.done < S.todos) S.done++; else { S.todos = 4 + Math.floor(Math.random() * 8); S.done = 0; } }
    if (Math.random() < .03) { S.files.push(S.n); S.wfiles++; }
    const g = 5 + S.todos * .35;
    if (g + S.pr + S.st + S.sl >= 80) { // shake: only the tool calls and traces leave
      S.spilled += Math.round(S.sl * 1.6); S.sl = 0; S.st = 7 + Math.random() * 3; S.shakes++; S.marks.push(S.n);
      flash([hz.rows[0], hz.rows[2], hz.rows[3], hz.steps[1]]);
    }
    S.buf.push([g, S.pr, S.st, S.sl]);
    if (S.buf.length > S.N) S.buf.shift();
  }
  const first = S.n - S.buf.length + 1;
  S.files = S.files.filter(i => i >= first); S.marks = S.marks.filter(i => i >= first);
  renderSession(first);
}
function renderSession(first) {
  const S = sess, b = S.buf, k = b.length - 1;
  if (k < 1) return;
  const X = i => (i / (S.N - 1) * 600).toFixed(1), Y = v => (200 - v * 2).toFixed(1);
  const band = (lo, hi) => {
    let top = '', bot = '';
    for (let i = 0; i <= k; i++) top += `${i ? 'L' : 'M'}${X(i)} ${Y(hi(b[i]))}`;
    for (let i = k; i >= 0; i--) bot += `L${X(i)} ${Y(lo(b[i]))}`;
    return top + bot + 'Z';
  };
  $('#a-g').setAttribute('d', band(() => 0, s => s[0]));
  $('#a-prompt').setAttribute('d', band(s => s[0], s => s[0] + s[1]));
  $('#a-state').setAttribute('d', band(s => s[0] + s[1], s => s[0] + s[1] + s[2]));
  $('#a-stale').setAttribute('d', band(s => s[0] + s[1] + s[2], s => s[0] + s[1] + s[2] + s[3]));
  $('#t-now').setAttribute('x1', X(k)); $('#t-now').setAttribute('x2', X(k));
  $('#t-marks').innerHTML = S.marks.map(m => `<line class="mk" x1="${X(m - first)}" x2="${X(m - first)}" y1="40" y2="200"/>`).join('');
  $('#w-ticks').innerHTML = S.files.map(i => `<line x1="${X(i - first)}" x2="${X(i - first)}" y1="3" y2="17"/>`).join('');
  const t = Math.floor(S.secs);
  $('#t-elapsed').textContent = `${Math.floor(t / 3600)}:${String(Math.floor(t / 60) % 60).padStart(2, '0')}:${String(t % 60).padStart(2, '0')}`;
  $('#t-events').textContent = Math.floor(S.events).toLocaleString('en');
  $('#t-shakes').textContent = S.shakes; $('#t-spilled').textContent = S.spilled;
  const [g, pr, st, sl] = b[k];
  $('#seg-g').style.width = `${g}%`; $('#seg-p').style.width = `${pr}%`; $('#seg-k').style.width = `${st}%`; $('#seg-s').style.width = `${sl}%`;
  $('#p-todo').textContent = `${todoNames[S.done % 12]} · ${S.done}/${S.todos}`;
  $('#p-s').textContent = `${S.spilled} → artifact://`;
  $('#p-w').textContent = S.wfiles;
}
live($('#horizon'), sessionStep);

/* ---------- 02 · verified: an endless event log; the projection is a fold of it, and a verifier owns every stop ---------- */
const goals = [
  ['Fix the intermittent login timeout', ['Trace timeout', 'Cap retry budget', 'Regression test', 'Check cache client']],
  ['Isolate annual proration credits', ['Find proration paths', 'Split credit calc', 'Backfill test', 'Update billing docs']],
  ['Cut flaky CI jobs', ['Collect flaky runs', 'Pin test seeds', 'Bound retries', 'Write report']],
  ['Migrate sessions to the new store', ['Map session fields', 'Dual-write', 'Verify parity', 'Switch reads']],
];
const toolCalls = [['bash', 'rg connectWithBackoff src/auth'], ['read', 'src/auth/session.ts'], ['edit', 'src/auth/session.ts · +9 −2'], ['bash', 'bun test auth'],
  ['grep', '"timeout|retry" logs/'], ['read', 'docs/auth.md'], ['edit', 'src/cache/client.ts · +4 −1'], ['bash', 'cargo test -p billing']];
const helperNames = ['scout', 'builder', 'reviewer', 'tester'];
const ledger = { seq: 18393, log: [], goal: -1, pending: false, acc: 0, st: { todos: [], done: 0, agents: {}, ctx: 6 } };
function nextEvent() {
  const L = ledger, st = { ...L.st, agents: { ...L.st.agents } };
  let ev;
  if (L.pending) { st.todos = goals[L.goal][1]; st.done = 0; L.pending = false; ev = ['todo.create', `${st.todos.length} items`, '']; }
  else if (st.done >= st.todos.length) { // goal met (or none yet): the next prompt
    L.goal = (L.goal + 1) % goals.length; L.pending = true; st.todos = []; st.done = 0; ev = ['prompt.user', goals[L.goal][0] + '…', ''];
  } else {
    const r = Math.random(), names = Object.keys(st.agents);
    if (st.ctx >= 80) { ev = ['context.shake', `${Math.round(st.ctx * 1.4)} tool outputs → artifact://`, '✓']; st.ctx = 28; }
    else if (r < .48) { const [t, d] = pick(toolCalls), fail = Math.random() < .15; ev = ['tool.call', `${t} · ${d}`, fail ? '✗' : '✓']; st.ctx += 2 + Math.random() * 4; }
    else if (r < .58) ev = ['permission', `${pick(['edit', 'bash'])} · accept_edits`, '✓'];
    else if (r < .7) {
      const asleep = names.filter(n => st.agents[n] === 'asleep'), busy = names.filter(n => st.agents[n] === 'running');
      if (busy.length && Math.random() < .5) { const n = pick(busy); st.agents[n] = 'asleep'; ev = ['subagent.sleep', `${n} · handoff kept`, '']; }
      else if (asleep.length && Math.random() < .5) { const n = pick(asleep); st.agents[n] = 'running'; ev = ['subagent.resume', `${n} · history intact`, '→']; }
      else { const n = pick(helperNames); st.agents[n] = 'running'; ev = ['subagent.spawn', `${n} · ${pick(st.todos).toLowerCase()}`, '→']; }
    } else if (r < .82) { ev = ['usage', `in ${(5 + Math.random() * 20).toFixed(1)}k · out ${(.5 + Math.random() * 2).toFixed(1)}k`, '']; st.ctx += 1 + Math.random() * 3; }
    else { st.done++; ev = ['todo.update', `${st.todos[st.done - 1]} → done`, '✓']; }
  }
  st.ctx = Math.min(84, st.ctx);
  L.st = st; L.log.push([++L.seq, ...ev, st]);
  if (L.log.length > 8) L.log.shift();
}
const evList = $('#events'), proj = $('#proj');
const pad = (rows, n = 4) => rows.join('') + '<div>&nbsp;</div>'.repeat(n - rows.length); // fixed row counts keep the panel's size
function renderReplay() {
  const log = ledger.log, n = log.length;
  evList.innerHTML = log.map(([q, k, d, m], j) => `<li class="${j < n ? 'on' : ''} ${j === n - 1 ? 'cur' : ''}"><span>${q}</span><span>${k}</span><span>${d}</span><span class="${m === '✗' ? 'er' : 'ok'}">${m}</span></li>`).join('');
  if (!n) return;
  const s = log[n - 1][4], tone = { running: 'ac', asleep: 'wa' };
  $('#seqlabel').textContent = `seq ${log[n - 1][0]}`;
  proj.innerHTML = `
    <div><h3>Todos</h3>${pad(s.todos.map((t, i) => `<div>${i < s.done ? '✓' : i === s.done ? '◐' : '○'} ${t}</div>`))}</div>
    <div><h3>Subagents</h3>${pad(Object.entries(s.agents).map(([a, st]) => `<div>${a} <span class="${tone[st]}">${st}</span></div>`))}</div>
    <div class="full"><h3>Context</h3><div>${Math.round(s.ctx)}% · ${Math.round(s.ctx * 2)}k/200k</div><div class="meter"><b style="width:${s.ctx}%"></b></div></div>`;
}
for (let i = 0; i < 8; i++) nextEvent();
renderReplay();

// the verify loop: a worker claims, an independent verifier decides; only a pass stops it
const gate = { lines: [], acc: 0, phase: 'claim', fails: 0, goal: 0 };
function gateStep() {
  const G = gate, todo = goals[G.goal][1];
  let line;
  if (G.phase === 'claim') { line = ['worker', G.fails ? `fixes ${G.fails} failure${G.fails > 1 ? 's' : ''}, claims done` : `${todo[Math.floor(Math.random() * 4)].toLowerCase()}, claims done`, 'claim', 'mu']; G.phase = 'verify'; $('#gate-state').textContent = 'verifying'; }
  else if (Math.random() < .45 && G.fails < 2) { G.fails = 1 + Math.floor(Math.random() * 3); line = ['verifier', `bun test · ${G.fails} failed`, '✗ continue', 'er']; G.phase = 'claim'; $('#gate-state').textContent = `✗ retry`; }
  else { line = ['verifier', `bun test · ${20 + Math.floor(Math.random() * 30)} passed`, '✓ stop', 'ok']; G.phase = 'claim'; G.fails = 0; G.goal = (G.goal + 1) % goals.length; $('#gate-state').textContent = '✓ verified'; }
  G.lines.push(line); if (G.lines.length > 4) G.lines.shift();
  $('#gate').innerHTML = G.lines.map(([who, text, tag, cls], j) => `<li class="on ${j === G.lines.length - 1 ? 'cur' : ''}"><span class="who ${who === 'verifier' ? 'v' : ''}">${who}</span><span>${text}</span><span class="${cls}">${tag}</span></li>`).join('');
}
for (let i = 0; i < 4; i++) gateStep();
live($('#verified'), dt => {
  if ((ledger.acc -= dt) <= 0) { ledger.acc = .35 + Math.random() * .45; nextEvent(); renderReplay(); }
  if ((gate.acc -= dt) <= 0) { gate.acc = .7 + Math.random() * .5; gateStep(); }
});

/* ---------- 03 · modular: assemble the runtime around hya-bare ---------- */
const bundles = [
  ['multi-agent', 'subagents · task'], ['plan', 'read-only planning'], ['goal', 'goal mode'], ['loop', 'verifier loop'],
  ['compaction', 'context rewriter'], ['network', 'webfetch · search'], ['workflow', 'stage DAGs'], ['agent-channels', 'team mailbox'],
  ['hashline', 'addressed edits'], ['coding-extras', 'workspace search'], ['workspace-files', 'file tracking'], ['direct-shell', '! shell'],
];
const cells = [[1, 1], [1, 2], [1, 3], [1, 4], [2, 1], [2, 4], [3, 1], [3, 4], [4, 1], [4, 2], [4, 3], [4, 4]];
const board = $('#board'), chips = $('#chips');
const on = new Set();
bundles.forEach(([n, d], i) => {
  const [r, col] = cells[i];
  const el = document.createElement('div');
  el.className = 'slot'; el.style.gridArea = `${r} / ${col}`;
  el.style.setProperty('--dx', `${(col - 2.5) * 10}px`); el.style.setProperty('--dy', `${(r - 2.5) * 10}px`);
  el.innerHTML = `<span>${n}</span><small>${d}</small>`;
  board.append(el);
  const b = document.createElement('button');
  b.type = 'button'; b.textContent = n; b.setAttribute('aria-pressed', 'false');
  b.addEventListener('click', () => { on.has(i) ? on.delete(i) : on.add(i); renderBoard(); });
  chips.append(b);
});
let profile = false;
function renderBoard() {
  const slots = $$('.slot', board), btns = $$('button', chips);
  bundles.forEach((_, i) => { slots[i].classList.toggle('on', on.has(i)); btns[i].setAttribute('aria-pressed', on.has(i)); });
  const all = on.size === bundles.length && profile;
  $('#count').textContent = `${all ? 21 : on.size}/21`;
  $('#cmdline').textContent = all ? 'hya bundle install --profile default -y'
    : on.size ? `hya bundle install ${[...on].sort((a, b) => a - b).map(i => 'hya/' + bundles[i][0]).join(' ')}` : 'hya --bare';
  profile = false;
}
$('#all').addEventListener('click', () => { bundles.forEach((_, i) => on.add(i)); profile = true; renderBoard(); });
$('#none').addEventListener('click', () => { on.clear(); renderBoard(); });
renderBoard();
let handsOn = 0, autoT = 0;
chips.addEventListener('click', () => (handsOn = 8)); $('#all').addEventListener('click', () => (handsOn = 8)); $('#none').addEventListener('click', () => (handsOn = 8));
live($('#modular'), dt => {
  if ((handsOn -= dt) > 0 || (autoT -= dt) > 0) return;
  autoT = .7 + Math.random() * .9;
  const r = Math.random();
  if (r < .05) { bundles.forEach((_, i) => on.add(i)); profile = true; }
  else if (r < .08) on.clear();
  else { // dock one more, or release one, keeping a few in place
    const i = Math.floor(Math.random() * bundles.length);
    if (on.has(i) && on.size > 3) on.delete(i); else on.add(i);
    if (on.size > 9) on.delete([...on][Math.floor(Math.random() * on.size)]);
  }
  renderBoard();
});

// the product: the same session plays in the terminal, then the browser, then the editor
const tuiLines = $$('#product .tui-main > *');
const windows = [['terminal', 'hya · fix login timeout · ~/src/acme-api', 'tty'], ['browser', 'hya web · fix login timeout', '127.0.0.1:3250'], ['editor', 'zed · acme-api · agent panel', 'ACP v1']];
const show = { n: 0, w: 0, acc: 0 };
tuiLines.forEach(l => l.classList.add('hid'));
live($('#product'), dt => {
  if ((show.acc -= dt) > 0) return;
  if (show.n < tuiLines.length) { tuiLines[show.n++].classList.remove('hid'); show.acc = .35; return; }
  show.n = 0; show.w = (show.w + 1) % windows.length; show.acc = .5; // next window, same session
  const [kind, title, url] = windows[show.w];
  $('#win-kind').textContent = kind; $('#win-title').textContent = title; $('#win-url').textContent = url;
  tuiLines.forEach(l => l.classList.add('hid'));
});
if (reduce) tuiLines.forEach(l => l.classList.remove('hid'));
document.fonts.ready.then(() => loops.forEach(l => l.kick()));
