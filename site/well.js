// Graviton hero: spacetime fabric. Every container is a body sitting in its
// own gravity well — its own VM. `grav run` dents the fabric, `fork` splits a
// body into a second well, `freeze` frosts a well, `migrate` slings a body to
// the paired Mac at the back of the field, `rm` lets the fabric relax.

const MAXW = 10, MAXR = 4;
const LOCAL = { x0: 0.0, x1: 5.0, z0: -4.4, z1: 1.0 };
const STUDIO = { x0: 4.2, x1: 7.0, z0: -9.4, z1: -6.4 };
const IMAGES = ['alpine', 'python:3.13-slim', 'postgres:17', 'node:22-alpine', 'redis:7', 'rust:1.85', 'nginx:1.27'];
const NAMES = ['api', 'cache', 'queue', 'auth', 'search', 'jobs', 'docs', 'edge', 'billing', 'mail'];

const LINE_VS = `
attribute vec2 a;
uniform mat4 uVP; uniform vec3 uEye; uniform float uT;
uniform vec4 uW[${MAXW}]; uniform float uF[${MAXW}]; uniform vec4 uR[${MAXR}];
varying float vD, vDist, vFrost, vX, vZ;
float H(vec2 p, out float frost){
  float h = 0.0; frost = 0.0;
  for (int i = 0; i < ${MAXW}; i++) {
    vec4 w = uW[i]; if (w.z <= 0.0) continue;
    vec2 d = p - w.xy; float r2 = dot(d, d); float ww = w.w * w.w;
    h -= w.z * ww / (ww + r2);
    frost += uF[i] * exp(-r2 / (ww * 2.6));
  }
  for (int j = 0; j < ${MAXR}; j++) {
    vec4 R = uR[j]; float age = uT - R.z;
    if (age < 0.0 || age > 4.5) continue;
    float f = length(p - R.xy) - age * 2.3;
    h += R.w * exp(-age * 0.85) * sin(f * 7.0) * exp(-f * f * 1.6);
  }
  return h;
}
void main(){
  float fr; float h = H(a, fr);
  vec3 P = vec3(a.x, h, a.y);
  vD = -h; vFrost = fr; vX = a.x; vZ = a.y; vDist = length(P - uEye);
  gl_Position = uVP * vec4(P, 1.0);
}`;
const LINE_FS = `
precision mediump float;
varying float vD, vDist, vFrost, vX, vZ;
uniform float uAlpha;
void main(){
  float d = clamp(vD / 1.15, 0.0, 1.0);
  vec3 c = mix(vec3(0.42, 0.45, 0.52), vec3(0.40, 0.53, 1.0), smoothstep(0.04, 0.55, d));
  c = mix(c, vec3(0.93, 0.95, 1.0), smoothstep(0.55, 1.0, d));
  float fz = clamp(vFrost, 0.0, 1.0);
  c = mix(c, vec3(0.78, 0.93, 1.0), fz);
  float fog = exp(-max(vDist - 4.2, 0.0) * 0.17);
  float a = (0.32 + d * 0.95 + fz * 0.4) * fog * smoothstep(8.4, 5.6, abs(vX - 2.0)) * smoothstep(3.8, 2.0, vZ) * uAlpha;
  gl_FragColor = vec4(c * a, a);
}`;
const PT_VS = `
attribute vec3 p; attribute vec4 c; attribute float s;
uniform mat4 uVP; uniform vec3 uEye; uniform float uScale;
varying vec4 vC; varying float vH;
void main(){ vC = c; vH = s < 0.0 ? 1.0 : 0.0; gl_Position = uVP * vec4(p, 1.0); gl_PointSize = abs(s) * uScale / length(p - uEye); }`;
const PT_FS = `
precision mediump float; varying vec4 vC; varying float vH;
void main(){
  vec2 q = gl_PointCoord * 2.0 - 1.0; float r = length(q);
  float body = smoothstep(0.34, 0.12, r) + exp(-r * r * 5.0) * 0.55;
  float halo = exp(-r * r * 4.0) * max(0.0, 1.0 - r);
  float a = mix(body, halo, vH) * vC.a;
  gl_FragColor = vec4(vC.rgb * a, a);
}`;

// ---------- small linear algebra ----------
const sub = (a, b) => [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
const dot = (a, b) => a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
const norm = (a) => { const l = Math.hypot(...a) || 1; return [a[0] / l, a[1] / l, a[2] / l]; };
const cross = (a, b) => [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]];
function viewProj(eye, target, fovY, aspect) {
  const f = norm(sub(target, eye)), r = norm(cross(f, [0, 1, 0])), u = cross(r, f);
  const t = 1 / Math.tan(fovY / 2), n = 0.1, fa = 60;
  const V = [r[0], u[0], -f[0], 0, r[1], u[1], -f[1], 0, r[2], u[2], -f[2], 0, -dot(r, eye), -dot(u, eye), dot(f, eye), 1];
  const P = [t / aspect, 0, 0, 0, 0, t, 0, 0, 0, 0, (fa + n) / (n - fa), -1, 0, 0, (2 * fa * n) / (n - fa), 0];
  const M = new Float32Array(16);
  for (let c = 0; c < 4; c++) for (let rr = 0; rr < 4; rr++) {
    let s = 0; for (let k = 0; k < 4; k++) s += P[k * 4 + rr] * V[c * 4 + k]; M[c * 4 + rr] = s;
  }
  return { M, f, r, u };
}
const ease = (k) => 1 - Math.pow(1 - Math.min(1, Math.max(0, k)), 3);
const spring = (k) => { k = Math.min(1, Math.max(0, k)); return 1 - Math.exp(-6 * k) * Math.cos(9 * k); };

export function spacetime(hero, { reduce = false, onLog = () => {} } = {}) {
  const cv = hero.querySelector('#st-gl'), hud = hero.querySelector('#st-hud');
  const gl = cv.getContext('webgl', { antialias: true, alpha: false, premultipliedAlpha: false, powerPreference: 'high-performance' });
  if (!gl) { hero.classList.add('no-gl'); return null; }
  const sh = (type, src) => { const s = gl.createShader(type); gl.shaderSource(s, src); gl.compileShader(s); if (!gl.getShaderParameter(s, gl.COMPILE_STATUS)) console.error(gl.getShaderInfoLog(s)); return s; };
  const program = (vs, fs) => { const p = gl.createProgram(); gl.attachShader(p, sh(gl.VERTEX_SHADER, vs)); gl.attachShader(p, sh(gl.FRAGMENT_SHADER, fs)); gl.linkProgram(p); if (!gl.getProgramParameter(p, gl.LINK_STATUS)) console.error(gl.getProgramInfoLog(p)); return p; };
  const LP = program(LINE_VS, LINE_FS), PP = program(PT_VS, PT_FS);
  const loc = (p, names) => Object.fromEntries(names.map((n) => [n, gl.getUniformLocation(p, n)]));
  const LU = loc(LP, ['uVP', 'uEye', 'uT', 'uW', 'uF', 'uR', 'uAlpha']);
  const PU = loc(PP, ['uVP', 'uEye', 'uScale']);

  // fabric: rows and columns of line segments over the plane
  const phone = () => innerWidth < 720;
  const NX = 170, NZ = 122, X0 = -6.4, X1 = 10.4, Z0 = -11.5, Z1 = 3.8;
  const verts = [];
  const gx = (i) => X0 + ((X1 - X0) * i) / (NX - 1), gz = (j) => Z0 + ((Z1 - Z0) * j) / (NZ - 1);
  for (let j = 0; j < NZ; j += 2) for (let i = 0; i < NX - 1; i++) verts.push(gx(i), gz(j), gx(i + 1), gz(j));
  for (let i = 0; i < NX; i += 2) for (let j = 0; j < NZ - 1; j++) verts.push(gx(i), gz(j), gx(i), gz(j + 1));
  const lineBuf = gl.createBuffer();
  gl.bindBuffer(gl.ARRAY_BUFFER, lineBuf);
  gl.bufferData(gl.ARRAY_BUFFER, new Float32Array(verts), gl.STATIC_DRAW);
  const nLine = verts.length / 2;
  const ptBuf = gl.createBuffer();
  const aLine = gl.getAttribLocation(LP, 'a');
  const aP = gl.getAttribLocation(PP, 'p'), aC = gl.getAttribLocation(PP, 'c'), aS = gl.getAttribLocation(PP, 's');

  const hx = hud.getContext('2d');
  let W = 1, Hh = 1, dpr = 1, cam = null;
  const eye = [0.4, 2.6, 6.4], target = [1.9, -0.6, -2.6], fov = (44 * Math.PI) / 180;
  // on phones the copy stacks over the fabric: aim the view at the open band above the console
  let shiftY = 0;
  // portrait tablets: the copy fills the top, so aim at the free band below the console
  const near = () => phone() || W / Hh < 1.15;
  function frameBand() {
    shiftY = 0;
    if (!near()) return;
    const hr = hero.getBoundingClientRect(), a = hero.querySelector('.hero-req'), b = hero.querySelector('.console');
    if (!a || !b || b.hidden) return;
    const cy = phone()
      ? (a.getBoundingClientRect().bottom + b.getBoundingClientRect().top) / 2 - hr.top - 70
      : (b.getBoundingClientRect().bottom + hr.bottom) / 2 - hr.top - 40;
    shiftY = 1 - (2 * cy) / Hh;
  }
  function size() {
    const r = hero.getBoundingClientRect();
    W = Math.max(1, Math.round(r.width)); Hh = Math.max(1, Math.round(r.height));
    frameBand();
    dpr = Math.min(devicePixelRatio || 1, 2);
    cv.width = Math.round(W * dpr); cv.height = Math.round(Hh * dpr);
    hud.width = cv.width; hud.height = cv.height;
    gl.viewport(0, 0, cv.width, cv.height);
  }

  // ---------- world state ----------
  let T = 0;
  const conts = [], ghosts = [], rips = [];
  const ptr = { x: 0, z: 0, d: 0, on: false, tx: 0, ty: 0, px: 0, py: 0 };
  let seq = 0;
  const pick = (a) => a[Math.floor(Math.random() * a.length)];
  function heightAt(x, z) {
    let h = 0;
    const wells = wellList();
    for (const w of wells) { const r2 = (x - w[0]) ** 2 + (z - w[1]) ** 2, ww = w[3] * w[3]; h -= (w[2] * ww) / (ww + r2); }
    for (const R of rips) { const age = T - R.t0; if (age < 0 || age > 4.5) continue; const f = Math.hypot(x - R.x, z - R.z) - age * 2.3; h += R.a * Math.exp(-age * 0.85) * Math.sin(f * 7) * Math.exp(-f * f * 1.6); }
    return h;
  }
  function wellList() {
    const out = [];
    for (const c of conts) if (c.depth > 0.004) out.push([c.x, c.z, c.depth, c.w, c.frost]);
    for (const g of ghosts) if (g.depth > 0.004) out.push([g.x, g.z, g.depth, g.w, 0]);
    if (ptr.d > 0.004) out.push([ptr.x, ptr.z, ptr.d, 0.55, 0]);
    return out.slice(0, MAXW);
  }
  const ripple = (x, z, a = 0.09) => { rips.push({ x, z, t0: T, a }); while (rips.length > MAXR) rips.shift(); };
  function freeSpot(box, near) {
    for (let k = 0; k < 60; k++) {
      const x = near ? near.x + (Math.random() - 0.5) * 2.6 : box.x0 + Math.random() * (box.x1 - box.x0);
      const z = near ? near.z + (Math.random() - 0.5) * 2.2 : box.z0 + Math.random() * (box.z1 - box.z0);
      if (x < box.x0 || x > box.x1 || z < box.z0 || z > box.z1) continue;
      if (conts.every((c) => Math.hypot(c.x - x, c.z - z) > 1.45)) return { x, z };
    }
    return null;
  }
  const inLocal = (c) => c.z > -5.6;
  function make(name, img, x, z, extra = {}) {
    const c = { id: ++seq, name, img, x, z, w: 0.42 + Math.random() * 0.08, depth: 0, target: 1.15 + Math.random() * 0.15,
      frost: 0, frostT: 0, born: T, form: 0.75, ang: Math.random() * 6.28, spd: 0.55 + Math.random() * 0.35, status: 'running',
      note: '', noteT: T, boot: 270 + Math.floor(Math.random() * 24), ...extra };
    conts.push(c); return c;
  }
  const say = (c, note, col) => { c.note = note; c.noteT = T; c.noteCol = col; };

  const actions = {
    run(at) {
      const local = conts.filter(inLocal);
      if (local.length >= 5) actions.rm();
      const s = at || freeSpot(LOCAL);
      if (!s) return;
      const used = new Set(conts.map((c) => c.name));
      const name = NAMES.find((n) => !used.has(n)) || 'job-' + seq;
      const img = pick(IMAGES);
      const c = make(name, img, s.x, s.z);
      say(c, `booting · ${img}`, 'accent');
      c.bootAt = T;
      ripple(s.x, s.z, 0.1);
      onLog({ cmd: `grav run -d --name ${name} ${img}`, out: `own micro-VM · booted to vsock in ${c.boot} ms` });
    },
    fork() {
      const src = conts.filter((c) => c.status === 'running' && inLocal(c) && !c.name.includes('canary'));
      if (!src.length) return actions.run();
      const p = pick(src);
      const s = freeSpot(LOCAL, p) || freeSpot(LOCAL);
      if (!s) return;
      if (conts.filter(inLocal).length >= 5) actions.rm(p);
      const c = make(`${p.name}-canary`, p.img, s.x, s.z, { status: 'forking', from: { x: p.x, z: p.z }, travel: 0.9 });
      say(c, `forked from ${p.name} · disk + running state`, 'accent');
      say(p, 'live-forked', 'accent');
      onLog({ cmd: `grav fork ${p.name} ${c.name}`, out: 'live fork of disk and running state' });
    },
    freeze() {
      const src = conts.filter((c) => c.status === 'running' && c.frost < 0.1);
      if (!src.length) return;
      const c = pick(src);
      c.status = 'frozen'; c.frostT = T;
      say(c, `frozen · ${c.name}-debug.tar.gz`, 'ice');
      onLog({ cmd: `grav freeze ${c.name} -o ${c.name}-debug.tar.gz`, out: 'frozen RAM + overlay exported · grav attach-frozen' });
    },
    migrate() {
      const src = conts.filter((c) => c.status === 'running' && inLocal(c));
      if (!src.length) return;
      if (conts.filter((c) => !inLocal(c)).length >= 2) {
        const old = conts.find((c) => !inLocal(c) && c.status === 'running');
        if (old) { old.status = 'leaving'; old.target = 0; }
      }
      const c = pick(src);
      const s = freeSpot(STUDIO) || { x: 5.6, z: -7.9 };
      ghosts.push({ x: c.x, z: c.z, w: c.w, depth: c.depth });
      c.from = { x: c.x, z: c.z }; c.x = s.x; c.z = s.z; c.depth = 0; c.status = 'moving'; c.born = T; c.travel = 1.5;
      say(c, 'live-migrating · TCP tunnel', 'accent');
      onLog({ cmd: `grav migrate ${c.name} studio`, out: 'running container moved to the paired Mac' });
    },
    rm(except) {
      const src = conts.filter((c) => c.status === 'running' && inLocal(c) && c !== except);
      if (!src.length) return;
      const c = src.reduce((a, b) => (a.born < b.born ? a : b));
      c.status = 'leaving'; c.target = 0;
      say(c, 'stopped · VM released', 'dim');
      onLog({ cmd: `grav stop ${c.name} && grav rm ${c.name}`, out: 'VM gone · fabric relaxes' });
    },
  };

  function step(dt) {
    for (const c of conts) {
      const age = T - c.born;
      if (c.status === 'forking' || c.status === 'moving') {
        if (age >= c.travel) {
          if (c.status === 'moving') { say(c, 'running on studio · paired Mac', 'accent'); ripple(c.x, c.z, 0.11); c.born = T; }
          c.status = 'running';
        } else if (c.status === 'forking') c.depth = c.target * ease(age / c.travel) * 0.9;
        continue;
      }
      if (c.status === 'leaving') { c.depth += (0 - c.depth) * Math.min(1, dt * 3.2); continue; }
      c.depth = c.target * spring(age / c.form);
      if (c.status === 'frozen') {
        c.frost = Math.min(1, (T - c.frostT) * 2.2);
        if (T - c.frostT > 7.5) { c.status = 'running'; say(c, 'thawed', 'dim'); }
      } else c.frost = Math.max(0, c.frost - dt * 0.9);
      if (c.frost < 0.5) c.ang += dt * c.spd * (1 - c.frost);
    }
    for (let i = conts.length - 1; i >= 0; i--) if (conts[i].status === 'leaving' && conts[i].depth < 0.01) conts.splice(i, 1);
    for (const g of ghosts) g.depth += (0 - g.depth) * Math.min(1, dt * 2.4);
    for (let i = ghosts.length - 1; i >= 0; i--) if (ghosts[i].depth < 0.01) ghosts.splice(i, 1);
    ptr.d += ((ptr.on ? 0.34 : 0) - ptr.d) * Math.min(1, dt * 4);
  }

  function bodyPos(c, back = 0) {
    const age = T - c.born;
    if ((c.status === 'forking' || c.status === 'moving') && c.from) {
      const k = ease(Math.max(0, age - back * 0.035) / c.travel);
      const x = c.from.x + (c.x - c.from.x) * k, z = c.from.z + (c.z - c.from.z) * k;
      const lift = c.status === 'moving' ? Math.sin(k * Math.PI) * 1.35 : Math.sin(k * Math.PI) * 0.25;
      return [x, heightAt(x, z) + 0.08 + lift, z];
    }
    const r = c.w * 0.36, a = c.ang - back * 0.11 * c.spd * (1 - c.frost);
    const x = c.x + Math.cos(a) * r, z = c.z + Math.sin(a) * r * 0.9;
    return [x, heightAt(x, z) + 0.07, z];
  }

  const WU = new Float32Array(MAXW * 4), FU = new Float32Array(MAXW), RU = new Float32Array(MAXR * 4);
  const pts = new Float32Array(1800 * 8);
  function render() {
    const aspect = W / Hh;
    const ph = near();
    // wide screens: slide the view so the wells fill the right of the hero, and come closer
    const k = Math.max(0, Math.min(0.5, aspect - 1.45));
    const e = ph ? [2.4 + ptr.px * 0.2, 4.0, 9.4] : [eye[0] - k * 1.7 + ptr.px * 0.35, eye[1] - k * 0.5 + ptr.py * 0.18, eye[2] - k * 1.2];
    const tg = ph ? [2.6, -0.6, -3.4] : [target[0] - k * 1.7, target[1], target[2]];
    cam = viewProj(e, tg, ph ? (58 * Math.PI) / 180 : fov, aspect);
    cam.eye = e;
    if (shiftY) for (let k = 0; k < 4; k++) cam.M[1 + 4 * k] += shiftY * cam.M[3 + 4 * k];
    gl.clearColor(0, 0, 0, 1); gl.clear(gl.COLOR_BUFFER_BIT);
    gl.enable(gl.BLEND); gl.blendFunc(gl.ONE, gl.ONE);

    WU.fill(0); FU.fill(0); RU.fill(0);
    wellList().forEach((w, i) => { WU.set([w[0], w[1], w[2], w[3]], i * 4); FU[i] = w[4]; });
    rips.forEach((R, i) => RU.set([R.x, R.z, R.t0, R.a], i * 4));
    gl.useProgram(LP);
    gl.uniformMatrix4fv(LU.uVP, false, cam.M); gl.uniform3fv(LU.uEye, e); gl.uniform1f(LU.uT, T);
    gl.uniform4fv(LU.uW, WU); gl.uniform1fv(LU.uF, FU); gl.uniform4fv(LU.uR, RU); gl.uniform1f(LU.uAlpha, 1);
    gl.bindBuffer(gl.ARRAY_BUFFER, lineBuf);
    gl.enableVertexAttribArray(aLine); gl.vertexAttribPointer(aLine, 2, gl.FLOAT, false, 0, 0);
    gl.drawArrays(gl.LINES, 0, nLine);
    gl.disableVertexAttribArray(aLine);

    // bodies + orbit trails
    let n = 0;
    const put = (p, c, s) => { if (n >= 1800) return; pts.set([p[0], p[1], p[2], c[0], c[1], c[2], c[3], s], n * 8); n++; };
    for (const c of conts) {
      const fade = c.status === 'leaving' ? c.depth : Math.min(1, (T - c.born) * 3 + (c.status === 'running' ? 0.3 : 0));
      const col = c.frost > 0.3 ? [0.8, 0.93, 1.0] : [0.92, 0.94, 1.0];
      const glow = c.frost > 0.3 ? [0.55, 0.8, 1.0] : [0.45, 0.58, 1.0];
      const trail = c.status === 'moving' ? 36 : c.status === 'forking' ? 22 : c.frost > 0.5 ? 0 : 26;
      for (let k = trail; k >= 1; k--) {
        const q = 1 - k / (trail + 1);
        put(bodyPos(c, k), [glow[0], glow[1], glow[2], q * q * 0.5 * fade], 26 + q * 14);
      }
      // a soft glow pooled at the bottom of the well
      const dz = Math.min(1, c.depth / 1.2);
      put([c.x, heightAt(c.x, c.z) + 0.05, c.z], [glow[0], glow[1], glow[2], 0.34 * dz * fade], -900);
      put(bodyPos(c), [col[0], col[1], col[2], fade], 120);
    }
    if (n) {
      gl.useProgram(PP);
      gl.uniformMatrix4fv(PU.uVP, false, cam.M); gl.uniform3fv(PU.uEye, e); gl.uniform1f(PU.uScale, dpr * (Hh / 900) * 1.0);
      gl.bindBuffer(gl.ARRAY_BUFFER, ptBuf);
      gl.bufferData(gl.ARRAY_BUFFER, pts.subarray(0, n * 8), gl.DYNAMIC_DRAW);
      gl.enableVertexAttribArray(aP); gl.enableVertexAttribArray(aC); gl.enableVertexAttribArray(aS);
      gl.vertexAttribPointer(aP, 3, gl.FLOAT, false, 32, 0);
      gl.vertexAttribPointer(aC, 4, gl.FLOAT, false, 32, 12);
      gl.vertexAttribPointer(aS, 1, gl.FLOAT, false, 32, 28);
      gl.drawArrays(gl.POINTS, 0, n);
      gl.disableVertexAttribArray(aP); gl.disableVertexAttribArray(aC); gl.disableVertexAttribArray(aS);
    }
    drawHud();
  }

  const project = (P) => {
    const v = cam.M, x = P[0], y = P[1], z = P[2];
    const cx = v[0] * x + v[4] * y + v[8] * z + v[12], cy = v[1] * x + v[5] * y + v[9] * z + v[13], cw = v[3] * x + v[7] * y + v[11] * z + v[15];
    if (cw <= 0.01) return null;
    return [(cx / cw * 0.5 + 0.5) * W, (1 - (cy / cw * 0.5 + 0.5)) * Hh];
  };
  const avoid = () => {
    const hr = hero.getBoundingClientRect();
    return [...hero.querySelectorAll('[data-avoid]')].map((el) => { const r = el.getBoundingClientRect(); return { l: r.left - hr.left - 10, t: r.top - hr.top - 10, r: r.right - hr.left + 10, b: r.bottom - hr.top + 10 }; }).filter((o) => o.r > o.l);
  };
  let avoidRects = [], avoidAt = -1;
  const MONO = '500 11px "IBM Plex Mono", ui-monospace, monospace';
  const MONO2 = '400 10.5px "IBM Plex Mono", ui-monospace, monospace';
  const COLS = { accent: '#8ea5ff', ice: '#cfeaff', dim: 'rgba(220,224,235,.5)' };
  function drawHud() {
    if (T - avoidAt > 0.5) { avoidRects = avoid(); avoidAt = T; }
    hx.setTransform(dpr, 0, 0, dpr, 0, 0);
    hx.clearRect(0, 0, W, Hh);
    const used = []; // labels already drawn this frame
    const hits = (l, t, r, b) => used.some((o) => r > o.l && l < o.r && b > o.t && t < o.b);
    // region marks on the fabric
    for (const [P, t1, t2] of [[[0.2, 0, 2.2], 'THIS MAC', 'gravitond · ~/Library/Application Support/Graviton'], [[5.0, 0, -10.2], 'STUDIO', 'paired Mac · pinned TLS :7843']]) {
      const s = project(P);
      if (!s) continue;
      hx.font = MONO2; const mw = Math.max(hx.measureText(t2).width, 80);
      if (s[0] < 20 || s[0] + mw > W - 8 || s[1] > Hh - 10 || s[1] < 80) continue;
      if (avoidRects.some((o) => s[0] + mw > o.l && s[0] - 12 < o.r && s[1] + 8 > o.t && s[1] - 24 < o.b)) continue;
      used.push({ l: s[0] - 12, t: s[1] - 24, r: s[0] + mw + 6, b: s[1] + 8 });
      hx.font = MONO; hx.fillStyle = 'rgba(235,238,245,.72)'; hx.fillText(t1, s[0], s[1] - 10);
      hx.font = MONO2; hx.fillStyle = 'rgba(200,205,220,.42)'; hx.fillText(t2, s[0], s[1] + 4);
      hx.fillStyle = 'rgba(235,238,245,.6)'; hx.fillRect(s[0] - 10, s[1] - 18, 4, 4);
    }
    for (const c of conts) {
      const b = project(bodyPos(c));
      if (!b) continue;
      const alpha = c.status === 'leaving' ? Math.min(1, c.depth * 1.4) : Math.min(1, (T - c.born) * 2.5 + 0.2);
      const lx = b[0] + 14, ly = b[1] - 56;
      const lines = [c.name.toUpperCase(), noteFor(c)];
      hx.font = MONO; const w1 = hx.measureText(lines[0]).width; hx.font = MONO2; const w2 = hx.measureText(lines[1]).width;
      const w = Math.max(w1, w2);
      if (lx + w > W - 8 || ly < 70) continue;
      if (avoidRects.some((o) => lx + w > o.l && lx - 16 < o.r && ly + 14 > o.t && ly - 14 < o.b)) continue;
      if (hits(lx - 6, ly - 14, lx + w + 6, ly + 20)) continue;
      used.push({ l: lx - 6, t: ly - 14, r: lx + w + 6, b: ly + 20 });
      hx.globalAlpha = alpha;
      hx.strokeStyle = 'rgba(230,234,245,.35)'; hx.lineWidth = 1;
      hx.beginPath(); hx.moveTo(b[0], b[1] - 9); hx.lineTo(b[0], ly + 6); hx.lineTo(lx - 4, ly + 6); hx.stroke();
      hx.font = MONO; hx.fillStyle = '#f2f4f8'; hx.fillText(lines[0], lx, ly);
      hx.font = MONO2; hx.fillStyle = COLS[c.noteCol] || 'rgba(220,224,235,.6)';
      hx.fillText(lines[1], lx, ly + 15);
      hx.globalAlpha = 1;
    }
  }
  function noteFor(c) {
    if (c.bootAt != null && T - c.bootAt < 1.6) {
      const k = Math.min(1, (T - c.bootAt) / 0.75);
      return k < 1 ? `booting · ${Math.round(c.boot * k)} ms` : `vsock ready · ${c.boot} ms`;
    }
    if (T - c.noteT < 4.5 && c.note) return c.note;
    if (c.status === 'frozen') return 'frozen · attach-frozen ready';
    return `${c.img} · own VM`;
  }

  // ---------- input ----------
  function ground(sx, sy) { // css px -> point on the plane y = 0
    const ndcX = (sx / W) * 2 - 1, ndcY = 1 - (sy / Hh) * 2 - shiftY;
    const t = Math.tan((near() ? 58 : 44) * Math.PI / 360);
    const d = norm([cam.f[0] + (cam.r[0] * ndcX * t * W) / Hh + cam.u[0] * ndcY * t, cam.f[1] + (cam.r[1] * ndcX * t * W) / Hh + cam.u[1] * ndcY * t, cam.f[2] + (cam.r[2] * ndcX * t * W) / Hh + cam.u[2] * ndcY * t]);
    if (d[1] >= -0.02) return null;
    const k = -cam.eye[1] / d[1];
    return { x: cam.eye[0] + d[0] * k, z: cam.eye[2] + d[2] * k };
  }
  hero.addEventListener('pointermove', (e) => {
    const r = hero.getBoundingClientRect();
    const sx = e.clientX - r.left, sy = e.clientY - r.top;
    ptr.tx = (sx / r.width - 0.5) * 2; ptr.ty = (sy / r.height - 0.5) * 2;
    if (!cam || e.target.closest('[data-avoid], a, button')) { ptr.on = false; return; }
    const g = ground(sx, sy);
    ptr.on = !!g; if (g) { ptr.x = g.x; ptr.z = g.z; }
    if (reduce) frame();
  }, { passive: true });
  hero.addEventListener('pointerleave', () => { ptr.on = false; ptr.tx = 0; ptr.ty = 0; if (reduce) frame(); });
  hero.addEventListener('click', (e) => {
    if (!cam || e.target.closest('[data-avoid], a, button')) return;
    const r = hero.getBoundingClientRect();
    const g = ground(e.clientX - r.left, e.clientY - r.top);
    if (!g || g.x < LOCAL.x0 - 1.2 || g.x > LOCAL.x1 + 1.0 || g.z < LOCAL.z0 - 0.6 || g.z > LOCAL.z1 + 1.4) return;
    if (conts.some((c) => Math.hypot(c.x - g.x, c.z - g.z) < 1.1)) return;
    hold(); actions.run(g); if (reduce) settle();
  });

  // ---------- timeline ----------
  const PLAN = ['run', 'fork', 'freeze', 'migrate', 'run', 'rm'];
  let planI = 0, nextAuto = 2.2, heldUntil = 0;
  const hold = () => { heldUntil = T + 14; nextAuto = T + 14; };
  function frame() { render(); }
  let last = 0;
  function tick(now) {
    const dt = last ? Math.min(0.05, (now - last) / 1000) : 0.016; last = now;
    T += dt;
    ptr.px += (ptr.tx - ptr.px) * 0.04; ptr.py += (ptr.ty - ptr.py) * 0.04;
    if (!reduce && T > nextAuto && T > heldUntil) { actions[PLAN[planI++ % PLAN.length]](); nextAuto = T + 3.6; }
    step(dt); render();
  }
  // reduced motion: jump straight to each state's settled frame
  function settle() { for (let i = 0; i < 120; i++) { T += 1 / 30; step(1 / 30); } render(); }

  // initial cast
  make('web', 'python:3.13-slim', 1.0, -0.6, { born: -5, boot: 283 });
  make('worker', 'alpine', 3.0, -3.3, { born: -5 });
  make('api', 'node:22-alpine', 3.9, 0.3, { born: -5 });
  make('db', 'postgres:17', 5.6, -7.9, { born: -5 });
  conts.forEach((c) => { c.depth = c.target; });

  size();
  addEventListener('resize', () => { size(); render(); }, { passive: true });
  let running = false, raf = 0, visible = true;
  const loop = (now) => { if (!running) return; tick(now); raf = requestAnimationFrame(loop); };
  const sync = () => {
    const want = !reduce && visible && !document.hidden;
    if (want && !running) { running = true; last = 0; raf = requestAnimationFrame(loop); }
    if (!want && running) { running = false; cancelAnimationFrame(raf); }
  };
  new IntersectionObserver((es) => { visible = es[0].isIntersecting; sync(); }).observe(hero);
  document.addEventListener('visibilitychange', sync);
  if (reduce) { settle(); if (document.fonts) document.fonts.ready.then(() => { frameBand(); render(); }); } else { sync(); if (document.fonts) document.fonts.ready.then(frameBand); }

  return {
    act(name) { hold(); actions[name](); if (reduce) settle(); },
  };
}
