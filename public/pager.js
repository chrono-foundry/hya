'use strict';
/* Section paging: on a large enough screen each section fills the viewport and the wheel, keys or a swipe slide to
   the next one. Every section plays its own animation, so nothing is held. Reduced motion, or a viewport a section
   does not fit, keeps normal scrolling. */
document.fonts.ready.then(() => { // measure the sections with their real fonts
  const secs = $$('main > section');
  const labels = [['开始', 'Start'], ['长程', 'Long horizon'], ['可验证', 'Verified'], ['模块化', 'Modular'], ['协作', 'Swarm'], ['产品', 'Product'], ['安装', 'Install']];
  const html = document.documentElement;
  if (reduce || !matchMedia('(min-width: 1000px) and (min-height: 640px)').matches) return;
  html.classList.add('paged');
  if (!secs.every(s => s.scrollHeight <= s.clientHeight + 1)) { html.classList.remove('paged'); return; }

  const pager = document.createElement('nav');
  pager.className = 'pager'; pager.setAttribute('aria-label', 'Sections');
  pager.innerHTML = labels.map(([zh, en], i) => `<button type="button" data-i="${i}"><svg viewBox="0 0 20 20" aria-hidden="true"><circle cx="10" cy="10" r="8"/></svg><span class="tip"><span data-zh>${zh}</span><span data-en>${en}</span></span></button>`).join('');
  const hint = document.createElement('div');
  hint.className = 'hint'; hint.setAttribute('aria-hidden', 'true');
  hint.innerHTML = '<span><span data-zh>继续滚动</span><span data-en>Keep scrolling</span> ↓</span>';
  document.body.append(pager, hint);
  const dots = [...pager.children];
  let cur = 0, moving = false;
  const ui = () => { dots.forEach((d, j) => d.toggleAttribute('aria-current', j === cur)); hint.hidden = cur === secs.length - 1; };

  function goTo(i) {
    i = Math.max(0, Math.min(secs.length - 1, i));
    if (i === cur || moving) return;
    moving = true; cur = i; ui();
    const from = scrollY, to = secs[i].offsetTop, t0 = performance.now(), D = 600;
    const ease = x => (x < .5 ? 4 * x * x * x : 1 - (-2 * x + 2) ** 3 / 2);
    const step = now => {
      const x = Math.min(1, (now - t0) / D);
      scrollTo(0, from + (to - from) * ease(x));
      if (x < 1) requestAnimationFrame(step); else moving = false;
    };
    requestAnimationFrame(step);
  }

  addEventListener('wheel', e => {
    if (e.ctrlKey) return;
    e.preventDefault();
    if (Math.abs(e.deltaY) > 4) goTo(cur + Math.sign(e.deltaY));
  }, { passive: false });
  addEventListener('keydown', e => {
    if (e.altKey || e.ctrlKey || e.metaKey || e.target.closest('input, textarea, select, [role=tablist]')) return;
    if (e.key === 'Home' || e.key === 'End') { e.preventDefault(); goTo(e.key === 'Home' ? 0 : secs.length - 1); return; }
    const dir = { ArrowDown: 1, PageDown: 1, ArrowUp: -1, PageUp: -1, ' ': e.shiftKey ? -1 : 1 }[e.key];
    if (!dir || (e.key === ' ' && e.target.closest('button, a'))) return;
    e.preventDefault(); goTo(cur + dir);
  });
  let y0 = 0;
  addEventListener('touchstart', e => { y0 = e.touches[0].clientY; }, { passive: true });
  addEventListener('touchmove', e => e.preventDefault(), { passive: false });
  addEventListener('touchend', e => { const dy = y0 - e.changedTouches[0].clientY; if (Math.abs(dy) > 40) goTo(cur + Math.sign(dy)); });

  pager.addEventListener('click', e => { const b = e.target.closest('button'); if (b) goTo(+b.dataset.i); });
  document.addEventListener('click', e => {
    const a = e.target.closest('a[href^="#"]:not([href="#"])');
    const i = a ? secs.indexOf(document.querySelector(a.getAttribute('href'))) : -1;
    if (i >= 0) { e.preventDefault(); goTo(i); }
  });
  document.addEventListener('focusin', e => { // keyboard focus moves the page with it
    const i = secs.findIndex(s => s.contains(e.target));
    if (i >= 0 && i !== cur && !moving) { cur = i; scrollTo(0, secs[i].offsetTop); ui(); }
  });
  addEventListener('resize', () => scrollTo(0, secs[cur].offsetTop));
  history.scrollRestoration = 'manual';
  scrollTo(0, 0); ui();
});
