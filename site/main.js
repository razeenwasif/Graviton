import { spacetime } from './well.js';

const reduce = matchMedia('(prefers-reduced-motion: reduce)').matches;
const $ = (s, r = document) => r.querySelector(s);
const $$ = (s, r = document) => [...r.querySelectorAll(s)];

function onScreenLoop(el, fn) {
  let on = false, raf = 0, vis = false;
  const tick = (now) => { if (!on) return; fn(now); raf = requestAnimationFrame(tick); };
  const sync = () => {
    const want = vis && !document.hidden;
    if (want && !on) { on = true; raf = requestAnimationFrame(tick); }
    if (!want && on) { on = false; cancelAnimationFrame(raf); }
  };
  new IntersectionObserver((es) => { vis = es[0].isIntersecting; sync(); }, { rootMargin: '60px' }).observe(el);
  document.addEventListener('visibilitychange', sync);
}

// ---------- nav ----------
const nav = $('#nav');
const navSync = () => nav.classList.toggle('scrolled', scrollY > 24);
addEventListener('scroll', navSync, { passive: true });
navSync();

// ---------- hero ----------
const term = $('#term');
const esc = (s) => s.replace(/[&<>]/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;' }[c]));
const st = spacetime($('.hero'), {
  reduce,
  onLog({ cmd, out }) {
    const li = document.createElement('li');
    li.innerHTML = `<b>${esc(cmd)}</b><span>${esc(out)}</span>`;
    term.prepend(li);
    while (term.children.length > 3) term.lastElementChild.remove();
  },
});
if (st) {
  $$('.cmds button').forEach((b) => b.addEventListener('click', () => {
    st.act(b.dataset.act);
    $$('.cmds button').forEach((x) => x.classList.toggle('on', x === b));
    setTimeout(() => b.classList.remove('on'), 900);
  }));
} else {
  $('.console').hidden = true;
}
if (!term.children.length) {
  term.innerHTML = '<li><b>grav ps</b><span>web · worker · api on this Mac · db on studio — four VMs</span></li>';
}

// ---------- reveal ----------
const rv = $$('.sec-head, .iso, .stack-stage, .layers, .tt-grid, .snap, .xr, .code, .dk-facts, .app-facts, .phone-stage, .tbl-wrap, .inst-dl');
rv.forEach((el) => el.classList.add('rv'));
const io = new IntersectionObserver((es) => {
  for (const e of es) if (e.isIntersecting) { e.target.classList.add('in'); io.unobserve(e.target); }
}, { threshold: 0.12, rootMargin: '0px 0px -6% 0px' });
rv.forEach((el) => io.observe(el));

// ---------- isolation toggle ----------
const iso = $('#iso'), isoCap = $('#iso-cap');
$$('[data-iso]').forEach((b) => b.addEventListener('click', () => {
  $$('[data-iso]').forEach((x) => x.setAttribute('aria-selected', String(x === b)));
  const shared = b.dataset.iso === 'shared';
  iso.dataset.mode = shared ? 'shared' : 'own';
  iso.setAttribute('aria-label', shared ? 'Six containers inside one shared VM' : 'Six containers, each inside its own VM');
  isoCap.textContent = shared
    ? 'Six containers, one kernel. Everything shares the VM the untrusted one runs in.'
    : 'Six containers, six kernels. A compromise in one stays in its own VM.';
}));

// ---------- anatomy: explode on view, highlight on hover ----------
const stack = $('#stack');
new IntersectionObserver((es) => { if (es[0].isIntersecting) stack.classList.add('open'); }, { threshold: 0.35 }).observe(stack);
const hot = (l) => {
  $$('.ly').forEach((x) => x.classList.toggle('hot', x.dataset.l === l));
  $$('#layers li').forEach((x) => x.classList.toggle('hot', x.dataset.l === l));
};
$$('#layers li').forEach((li) => {
  li.tabIndex = 0;
  li.addEventListener('mouseenter', () => hot(li.dataset.l));
  li.addEventListener('focus', () => hot(li.dataset.l));
});
$('#layers').addEventListener('mouseleave', () => hot(null));
if (!reduce) {
  let li = 0, last = 0, user = 0;
  $('#layers').addEventListener('pointerenter', () => { user = performance.now(); });
  onScreenLoop(stack, (now) => {
    if (now - user < 6000 || now - last < 1800) return;
    last = now; hot(String(li++ % 6));
  });
}

// ---------- x-ray stream ----------
const EVENTS = [
  ['dns', 'query api.github.com', 'api.github.com'],
  ['net', 'tcp connect api.github.com:443', 'api.github.com'],
  ['proc', 'exec python3 worker.py', null],
  ['file', 'write /srv/out/report.json', null],
  ['dns', 'query pypi.org', 'pypi.org'],
  ['net', 'tcp connect pypi.org:443', 'pypi.org'],
  ['file', 'open /etc/resolv.conf', null],
  ['proc', 'exec curl -sS https://example.com', null],
  ['net', 'tcp connect example.com:443', 'example.com'],
  ['dns', 'query registry-1.docker.io', 'registry-1.docker.io'],
];
let policy = 'allow';
const verdict = (host) => {
  if (!host) return ['na', '—'];
  if (policy === 'unrestricted') return ['ok', 'allowed'];
  if (policy === 'offline') return ['no', 'blocked'];
  return host === 'api.github.com' ? ['ok', 'allowed'] : ['no', 'blocked'];
};
const xr = $('#xr');
let xi = 0, clock = 0;
function pushEvent() {
  const [k, m, host] = EVENTS[xi++ % EVENTS.length];
  const [cls, txt] = verdict(host);
  clock += 0.37 + Math.random() * 0.9;
  const li = document.createElement('li');
  li.innerHTML = `<span class="t">${clock.toFixed(2)}s</span><span class="k">${k}</span><span class="m">${m}</span><span class="v ${cls}">${txt}</span>`;
  xr.append(li);
  while (xr.children.length > 12) xr.firstElementChild.remove();
}
for (let i = 0; i < 9; i++) pushEvent();
const restamp = () => $$('#xr li').forEach((li, i) => {
  const m = li.querySelector('.m').textContent;
  const ev = EVENTS.find((e) => e[1] === m);
  const [cls, txt] = verdict(ev && ev[2]);
  const v = li.querySelector('.v'); v.className = `v ${cls}`; v.textContent = txt;
});
$$('[data-pol]').forEach((b) => b.addEventListener('click', () => {
  $$('[data-pol]').forEach((x) => x.setAttribute('aria-checked', String(x === b)));
  policy = b.dataset.pol; restamp();
}));
if (!reduce) {
  let last = 0;
  onScreenLoop($('.xr'), (now) => { if (now - last > 1300) { last = now; pushEvent(); } });
}

// ---------- phone sparklines ----------
const sparks = $$('#phlist .spark polyline');
const series = sparks.map((_, i) => Array.from({ length: 24 }, (_, k) => (i === 3 ? 0.08 : 0.3 + 0.25 * Math.sin(k * 0.6 + i) + Math.random() * 0.2)));
const drawSparks = () => sparks.forEach((pl, i) => {
  pl.setAttribute('points', series[i].map((v, k) => `${(k * 60) / 23},${(17 - v * 15).toFixed(1)}`).join(' '));
  if (i === 3) pl.style.stroke = '#cfeaff';
});
drawSparks();
if (!reduce) {
  let last = 0;
  onScreenLoop($('.phone'), (now) => {
    if (now - last < 650) return; last = now;
    series.forEach((s, i) => { if (i === 3) return; s.shift(); s.push(Math.max(0.05, Math.min(1, s[s.length - 1] + (Math.random() - 0.5) * 0.35))); });
    drawSparks();
  });
}

// ---------- tabs ----------
const tabs = $$('.qs-tabs [role="tab"]');
const sel = (t) => tabs.forEach((x) => {
  const on = x === t; x.setAttribute('aria-selected', String(on)); x.tabIndex = on ? 0 : -1;
  $('#' + x.getAttribute('aria-controls')).hidden = !on;
});
tabs.forEach((t, i) => {
  t.tabIndex = i ? -1 : 0;
  t.addEventListener('click', () => sel(t));
  t.addEventListener('keydown', (e) => {
    const d = e.key === 'ArrowRight' ? 1 : e.key === 'ArrowLeft' ? -1 : 0;
    if (!d) return; const n = tabs[(i + d + tabs.length) % tabs.length]; sel(n); n.focus();
  });
});

// ---------- copy ----------
$$('[data-copy]').forEach((b) => b.addEventListener('click', async () => {
  try { await navigator.clipboard.writeText($('#' + b.dataset.copy).innerText); b.textContent = 'Copied'; }
  catch { b.textContent = 'Select & copy'; }
  setTimeout(() => (b.textContent = 'Copy'), 1600);
}));

// the line mask clips descenders once the title has risen; lift it
setTimeout(() => $$('.hero-title .hl').forEach((h) => (h.style.overflow = 'visible')), reduce ? 0 : 1500);
