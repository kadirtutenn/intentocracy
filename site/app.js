(() => {
'use strict';
const $ = (s, r = document) => r.querySelector(s);
const $$ = (s, r = document) => [...r.querySelectorAll(s)];
const clamp = (v, a = 0, b = 1) => Math.min(b, Math.max(a, v));
const lerp = (a, b, t) => a + (b - a) * t;
const ease = t => t < .5 ? 4 * t * t * t : 1 - Math.pow(-2 * t + 2, 3) / 2;
const sleep = ms => new Promise(r => setTimeout(r, ms));
const reduce = matchMedia('(prefers-reduced-motion: reduce)').matches;
const hash = s => { let h = 2166136261; for (const c of s) h = Math.imul(h ^ c.charCodeAt(0), 16777619); return h >>> 0; };
const rng = seed => () => { seed = seed + 0x6D2B79F5 | 0; let t = Math.imul(seed ^ seed >>> 15, 1 | seed); t = t + Math.imul(t ^ t >>> 7, 61 | t) ^ t; return ((t ^ t >>> 14) >>> 0) / 4294967296; };

/* ---------- generated worlds: value noise, scenes, ordered dither ---------- */
function noise(seed) {
  const h = (x, y) => { const n = Math.sin(x * 127.1 + y * 311.7 + seed * 74.7) * 43758.5453; return n - Math.floor(n); };
  const sm = t => t * t * (3 - 2 * t);
  const n = (x, y) => {
    const xi = Math.floor(x), yi = Math.floor(y), u = sm(x - xi), v = sm(y - yi);
    const a = h(xi, yi), b = h(xi + 1, yi), c = h(xi, yi + 1), d = h(xi + 1, yi + 1);
    return a + (b - a) * u + (c - a) * v + (a - b - c + d) * u * v;
  };
  return (x, y, o = 4) => { let s = 0, amp = .5, f = 1, norm = 0; for (let i = 0; i < o; i++) { s += amp * n(x * f, y * f); norm += amp; f *= 2.03; amp *= .5; } return s / norm; };
}

// x is centred and aspect-corrected, y runs 0 (top) to 1 (bottom); return brightness 0..1
const SCENES = {
  dawn(x, y, N, o = 0) {
    x -= o;
    const hz = .64;
    if (y < hz) {
      const d = Math.hypot(x, (y - hz) * 1.15);
      let v = .1 + .5 * Math.pow(y / hz, 1.8) + .6 * Math.pow(Math.max(0, 1 - d / .45), 2);
      const c = N(x * 2.2 + 9, y * 5.5);
      if (c > .57 && y < .55) v = Math.max(v * .55, .3 + (c - .57) * 2.4 * (1 - y * .5));
      return d < .075 ? 1 : v;
    }
    const t = (y - hz) / (1 - hz);
    const path = Math.max(0, 1 - Math.abs(x) / (.04 + t * .3)) * (1 - t * .7) * (N(x * 18, y * 70, 2) > .45 ? 1 : .25);
    return .05 + .18 * N(x * 3, y * 24) + .7 * path;
  },
  agate(x, y, N) {
    const d = Math.hypot(x * .9 + .15, (y - .45) * 1.3) + .3 * N(x * 2.5, y * 2.5);
    if (d < .1) return .45 + .6 * N(x * 40, y * 40, 2);
    const b = .5 + .5 * Math.sin(d * 44);
    return d > 1.05 ? .82 : .12 + .8 * b * (.5 + .5 * N(x * 9, y * 9));
  },
  planet(x, y, N) {
    const R = 1.25, d = Math.hypot(x, y - 1.62);
    if (d < R) return Math.min(1, (.16 + .62 * Math.max(0, N(x * 4 + 3, y * 10, 5) - .4) * 2.2) * (1 - .35 * Math.max(0, -x)) + (R - d < .02 ? .55 : 0));
    const g = Math.max(0, 1 - (d - R) / .17);
    return Math.max(.03 + .78 * g * g, N(x * 70 + 1, y * 70, 1) > .93 ? .85 : 0);
  },
  canopy(x, y, N) {
    const l = N(x * 5.5, y * 5.5, 5), light = Math.max(0, 1 - Math.hypot(x - .2, y - .05) * 1.05);
    return l > .5 ? .08 + .6 * light * Math.min(1, (l - .5) * 4) : .62 + .38 * light;
  },
  sea(x, y, N) {
    const hz = .42;
    if (y < hz) return .5 + .38 * (y / hz) - (N(x * 2.5, y * 7) > .62 ? .22 : 0);
    const t = (y - hz) / (1 - hz), w = Math.sin(y * 85 / (t + .15) + N(x * 4, y * 12) * 4);
    return .15 + .34 * (w * .5 + .5) * (1 - .6 * t) + .22 * (1 - t);
  },
  peaks(x, y, N) {
    for (let k = 3; k >= 0; k--) {
      const ridge = .4 + k * .13 - .2 * Math.pow(N(x * (1.4 + k * .7) + k * 7.3, k * 3.1, 5), 1.3);
      if (y > ridge) return k === 0 && y < ridge + .03 ? .95 : .08 + .13 * (3 - k) + .08 * N(x * 9, y * 9);
    }
    return .55 + .4 * y;
  },
  night(x, y, N) {
    if (y > .84 - .06 * N(x * 3, 2)) return .02;
    const band = Math.exp(-Math.pow(y - .45 - .3 * x, 2) / .03) * N(x * 5, y * 5, 5);
    const s = N(x * 110 + .5, y * 110 + .5, 1);
    return Math.max(.04 + .75 * band, s > .9 ? (s - .9) * 10 : 0);
  },
  dunes(x, y, N) {
    if (y < .4) return .84 - .5 * y + (Math.hypot(x - .3, y - .17) < .06 ? .2 : 0);
    const r = Math.sin(x * 5 + y * 28 + N(x * 1.5, y * 2) * 5);
    return (r > 0 ? .55 + .35 * r : .2 + .15 * (r + 1)) * (.6 + .4 * (1 - y));
  },
};

// architecture is drawn in (X, Y): centred on anchor o, scaled by k about the horizon so it fits portrait screens
const NET = (() => { const r = rng(2026), pts = []; for (let i = 0; i < 14; i++) { const a = i / 14 * Math.PI * 2 + r() * .3; pts.push([Math.cos(a) * (.36 + r() * .1), .45 + Math.sin(a) * (.22 + r() * .06)]); } return pts; })();
const seg = (px, py, ax, ay, bx, by) => { const dx = bx - ax, dy = by - ay, t = clamp(((px - ax) * dx + (py - ay) * dy) / (dx * dx + dy * dy)); return Math.hypot(px - ax - t * dx, py - ay - t * dy); };
Object.assign(SCENES, {
  babylon(x, y, N, o, k) {
    const hz = .74, X = (x - o) / k, Y = (y - hz) / k;
    if (y >= hz) return .1 + .2 * N(x * 3, y * 20) + .12 * Math.sin(x * 10 + y * 90 + N(x, y * 3) * 6);
    if (Math.abs(X) < .022 && Y > -.2) return .26;
    let top = 0;
    for (const [w, h] of [[.36, .07], [.27, .065], [.19, .06], [.12, .055], [.06, .05]]) {
      if (Y < top && Y >= top - h && Math.abs(X) < w) return X < -w + .02 ? .42 : .07;
      top -= h;
    }
    const sd = Math.hypot(X - .22, Y + .33);
    if (sd < .07) return 1;
    return .28 + .5 * Math.pow(y / hz, 1.4) + .4 * Math.pow(Math.max(0, 1 - sd / .4), 2) - (N(x * 2, y * 9) > .64 ? .12 : 0);
  },
  rome(x, y, N, o, k) {
    const b = .86, X = (x - o) / k, Y = (y - b) / k + b;
    if (Y >= b) return .42 + .25 * (Math.floor((Y - b) / .028) & 1) + .06 * N(x * 9, y * 9);
    if (Y > .31) {
      for (let c = 0; c < 5; c++) {
        const d = X - (-.38 + c * .19);
        if (Math.abs(d) < .048) return .3 + .6 * (1 - (d + .048) / .096) - (Math.floor(d * 140) & 1 ? .08 : 0);
      }
      if (Math.abs(X) < .46) return .08;
    }
    if (Y > .23 && Y <= .31 && Math.abs(X) < .46) return Y > .28 ? .45 : .82;
    if (Y > .1 && Y <= .23 && Math.abs(X) < .46 * (Y - .1) / .13) return .7;
    return .16 + .42 * y + .1 * N(x * 2, y * 4) + .2 * Math.max(0, 1 - Math.hypot(x + .4, y - .6) / .6);
  },
  athens(x, y, N, o, k) {
    const hz = .76, X = (x - o) / k, Y = (y - hz) / k + hz;
    if (Y > .56 && Y <= .6 && Math.abs(X) < .17) return .12;
    if (Y > .47 && Y <= .56 && Math.abs(X) < .15 && ((X + .15) / .0375) % 1 < .55) return .1;
    if (Y > .44 && Y <= .47 && Math.abs(X) < .16) return .12;
    if (Y > .4 && Y <= .44 && Math.abs(X) < .16 * (Y - .4) / .04) return .12;
    if (Y > .6 + .9 * X * X) return .16 + .16 * N(x * 6, y * 6);
    if (y > hz) return .45 + .2 * Math.sin(y * 160 + N(x * 4, y * 20) * 4);
    return .58 + .3 * y + (N(x * 1.6 + 4, y * 3.5, 5) > .6 ? .2 : 0);
  },
  sui(x, y, N, o, k) {
    const X = (x - o) / k, Y = (y - .62) / k + .62;
    for (let i = 0; i < 5; i++) {
      const bb = .6 - i * .05;
      if (Y > bb - .032 && Y <= bb && Math.abs(X) < .034 - i * .004) return .1;
      if (Y > bb - .05 && Y <= bb - .032 && Math.abs(X) < (.07 - i * .009) * (1 - (bb - .032 - Y) / .036)) return .06;
    }
    if (Math.abs(X) < .004 && Y > .29 && Y <= .35) return .1;
    if (Y > .6 + 1.4 * X * X) return .1;
    for (let j = 3; j >= 0; j--) {
      const ridge = .4 + j * .13 - .2 * Math.pow(N(x * (1.4 + j * .7) + j * 7.3, j * 3.1, 5), 1.3);
      if (y > ridge) return .14 + .15 * (3 - j) + .12 * Math.max(0, 1 - (y - ridge) * 9);
    }
    return .6 + .35 * y;
  },
  carta(x, y, N, o, k) {
    const hz = .7, X = (x - o) / k, Y = (y - hz) / k + hz;
    if (Y < hz) {
      for (const c of [-.12, .14]) if (Math.abs(X - c) < .022 && Y > .58 && !(Y < .592 && Math.floor((X - c + .022) / .011) & 1)) return .22;
      if ((Math.abs(X - .01) < .13 && Y > .63) || (Math.abs(X - .01) < .04 && Y > .55)) return .22;
    }
    if (y >= hz) {
      if (Math.abs(x - o * .4 + .15 - (y - hz) * 1.6) < .015 + (y - hz) * .5) return .82 + .1 * N(x * 9, y * 30);
      return .18 + .28 * N(x * 7, y * 28);
    }
    const c = N(x * 1.8, y * 3.4, 5);
    if (c > .54 && y < .62) return c > .6 ? .78 + .22 * (1 - y) : .55;
    return .42 + .35 * y;
  },
  divan(x, y, N, o, k) {
    const hz = .7, X = (x - o) / k, Y = (y - hz) / k + hz, sil = .05;
    if (Math.hypot(X - .48, y - .26) < .045 && Math.hypot(X - .498, y - .25) > .04) return 1;
    if (y < hz) {
      if (Math.abs(X) < .36 && Y > .62) return sil;
      if (Y <= .62 && Math.hypot(X, (Y - .62) / .85) < .15) return sil;
      if (Math.abs(X) < .004 && Y > .43 && Y <= .5) return sil;
      for (const sd of [-1, 1]) {
        if (Y <= .64 && Math.hypot(X - sd * .17, Y - .64) < .08) return sil;
        if (Y <= .66 && Math.hypot(X - sd * .28, Y - .66) < .045) return sil;
        for (const m of [.3, .4]) {
          const d = Math.abs(X - sd * m);
          if (Y > .32 && d < .009) return sil;
          if (Y > .26 && Y <= .32 && d < .009 * (Y - .26) / .06) return sil;
          if (((Y > .42 && Y < .432) || (Y > .52 && Y < .532)) && d < .016) return sil;
        }
      }
      return .12 + .72 * Math.pow(y / hz, 2.2) + (y < .4 && N(x * 80, y * 80, 1) > .94 ? .6 : 0);
    }
    const t = y - hz;
    return .08 + .3 * (Math.sin(y * 85 / (t + .15) + N(x * 4, y * 12) * 4) * .5 + .5) * Math.max(0, 1 - t * 2.6) + .25 * Math.max(0, 1 - t * 5);
  },
  hall(x, y, N, o, k) {
    const hz = .8, X = (x - o) / k, Y = (y - hz) / k + hz, s = .07;
    if (y >= hz) return .12 + .12 * N(x * 6, y * 20);
    if (Math.abs(X) < .32 && Y > .58) {
      const col = ((X + .32) / .064) % 1, lit = (Y > .62 && Y < .67) || (Y > .71 && Y < .76);
      return lit && col > .32 && col < .68 ? .8 : s;
    }
    if (Y > .53 && Y <= .58 && Math.abs(X) < .32 - (.58 - Y) * 1.6) return s;
    if (Math.abs(X) < .06 && Y > .36 && Y <= .58) return Math.hypot(X, Y - .43) < .026 ? .85 : s;
    if (Math.abs(X) < .042 && Y > .29 && Y <= .36) return s;
    if (Y > .25 && Y <= .29 && Math.hypot(X, (Y - .29) * 1.4) < .042) return s;
    if (Y > .15 && Y <= .25 && Math.abs(X) < .012 * (Y - .15) / .1) return s;
    if (Y > .6 && Math.abs(X) > .35 && N(x * 9, y * 9) > .42) return .12;
    return .3 + .6 * Math.pow(y / hz, 1.6) - (N(x * 1.5, y * 6) > .6 ? .15 : 0);
  },
  network(x, y, N, o, k) {
    const X = (x - o) / k, Y = (y - .45) / k + .45, c = Math.hypot(X, Y - .45);
    if (c < .028) return 1;
    let v = .04 + .32 * Math.exp(-Math.pow(y - .5 - .25 * x, 2) / .04) * N(x * 5, y * 5, 5) + .55 * Math.pow(Math.max(0, 1 - c / .14), 2);
    const st = N(x * 110 + .5, y * 110 + .5, 1);
    if (st > .92) v = Math.max(v, (st - .92) * 9);
    NET.forEach(([px, py], i) => {
      const d = Math.hypot(X - px, Y - py), [qx, qy] = NET[(i + 1) % NET.length];
      if (d < .012) v = Math.max(v, .92); else if (d < .035) v = Math.max(v, .1 + .5 * (1 - d / .035));
      if (seg(X, Y, px, py, qx, qy) < .005) v = Math.max(v, .42);
      if (seg(X, Y, 0, .45, px, py) < .004) v = Math.max(v, .62);
    });
    return v;
  },
});

const PAL = {
  amber: ['#2b1205', '#7d3a12', '#cf7a35', '#f1c690', '#fcf5ea'],
  ocean: ['#020611', '#0b2457', '#2b62c9', '#9cc3ff', '#ffffff'],
  forest: ['#050f08', '#18331a', '#4a7530', '#a8c46c', '#eef4d6'],
  dusk: ['#120a24', '#3b1d55', '#8a3e78', '#e48b7c', '#ffe1b8'],
  steel: ['#0b0f14', '#2a3440', '#5f7183', '#aebccb', '#f2f5f8'],
  rose: ['#1a0710', '#5a1730', '#b13e5d', '#f09bb0', '#fff0f3'],
  sand: ['#1c1206', '#5c3d16', '#a87a3c', '#e3c38d', '#fbf1dc'],
  teal: ['#03130f', '#0d3b35', '#1f7a6c', '#79cbb8', '#e8fbf6'],
  lapis: ['#070d33', '#16246B', '#2F4FC4', '#CDA349', '#F8EBC4'],
  night: ['#0a1240', '#16246B', '#22389A', '#6E86E6', '#F8EBC4'],
  gold: ['#3b2a0b', '#7c5a1d', '#c9a043', '#efd389', '#fff6dc'],
};
const rgb = h => [1, 3, 5].map(i => parseInt(h.slice(i, i + 2), 16));
const BAYER = [0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5].map(v => (v + .5) / 16);

function ditherInto(img, pal, valueAt, alphaAt) {
  const cols = pal.map(rgb), n = cols.length - 1, { width: W, height: H, data } = img;
  for (let y = 0; y < H; y++) for (let x = 0; x < W; x++) {
    const i = (y * W + x) * 4;
    if (alphaAt && !alphaAt(x, y)) { data[i + 3] = 0; continue; }
    const c = cols[clamp(Math.floor(clamp(valueAt(x, y)) * n + BAYER[(y & 3) * 4 + (x & 3)]), 0, n)];
    data[i] = c[0]; data[i + 1] = c[1]; data[i + 2] = c[2]; data[i + 3] = 255;
  }
  return img;
}

const cache = new Map();
function grid(canvas) {
  const r = canvas.getBoundingClientRect(), cell = Math.max(3, Math.round(Math.max(innerWidth, innerHeight) / 300));
  return [Math.ceil((r.width || innerWidth) / cell), Math.ceil((r.height || innerHeight) / cell)];
}
function sceneImage(ctx, scene, pal, seed, W, H, o = 0) {
  const key = [scene, pal, seed, o, W, H].join();
  let img = cache.get(key);
  if (!img) {
    const N = noise(seed), f = SCENES[scene], a = W / H, k = clamp(a / 1.9, .5, 1);
    img = ditherInto(ctx.createImageData(W, H), PAL[pal], (x, y) => f((x / W - .5) * a, y / H, N, o, k));
    cache.set(key, img);
  }
  return img;
}
function paint(canvas, scene, pal, seed, o = 0) {
  const [W, H] = grid(canvas);
  if (!W || !H) return;
  if (canvas.width !== W || canvas.height !== H) { canvas.width = W; canvas.height = H; }
  const ctx = canvas.getContext('2d');
  ctx.putImageData(sceneImage(ctx, scene, pal, seed, W, H, o), 0, 0);
}

/* ---------- agent seals: a mark derived from the name, never a borrowed logo ---------- */
function sigil(name) {
  const h = hash(name), ticks = 5 + h % 8, sides = 3 + (h >> 4) % 4, rot = (h >> 8) % 90;
  let t = '';
  for (let i = 0; i < ticks; i++) {
    const a = (i / ticks) * Math.PI * 2 + rot / 57.3;
    t += `<line x1="${12 + Math.cos(a) * 11}" y1="${12 + Math.sin(a) * 11}" x2="${12 + Math.cos(a) * 8.4}" y2="${12 + Math.sin(a) * 8.4}"/>`;
  }
  const pts = Array.from({ length: sides }, (_, i) => { const a = (i / sides) * Math.PI * 2 - Math.PI / 2 + rot / 40; return `${(12 + Math.cos(a) * 5).toFixed(2)},${(12 + Math.sin(a) * 5).toFixed(2)}`; }).join(' ');
  return `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true">${t}<polygon points="${pts}" fill="currentColor" stroke="none"/></svg>`;
}

/* ---------- I. arrival: hard cuts, then the era is born ---------- */
const INTRO = [
  ['Claude Code', 'agate', 'amber'], ['Codex', 'planet', 'ocean'], ['OpenCode', 'canopy', 'forest'], ['Antigravity', 'sea', 'dusk'],
  ['Opus', 'dawn', 'amber'], ['Gemini CLI', 'night', 'ocean'], ['Sonnet', 'dunes', 'sand'], ['Cursor', 'peaks', 'steel'],
  ['Haiku', 'sea', 'teal'], ['GPT-5.6', 'agate', 'steel'], ['Aider', 'canopy', 'teal'], ['Grok', 'dawn', 'dusk'],
  ['Qwen Code', 'peaks', 'rose'], ['Ollama', 'dunes', 'amber'], ['Kimi', 'night', 'rose'], ['DeepSeek', 'planet', 'teal'],
  ['Mistral', 'peaks', 'amber'], ['Llama', 'canopy', 'sand'], ['Goose', 'dunes', 'rose'], ['Cline', 'planet', 'dusk'],
  ['Amp', 'agate', 'rose'], ['Copilot', 'sea', 'steel'], ['Devin', 'dawn', 'forest'], ['Windsurf', 'sea', 'ocean'],
].map(([name, scene, pal], i) => ({ name, scene, pal, seed: 11 + i * 7 }));

const open = $('#open'), oc = $('#openCanvas'), cut = $('.cut'), cutName = $('.cut-name'), cutSig = $('.cut-sigil');
let run = 0, cutting = false;
// on wide screens the sun rises to the right of the headline
const heroSun = () => innerWidth > 700 ? (innerWidth / innerHeight) * .22 : 0;
function land() {
  run++; cutting = false;
  cut.classList.remove('show'); open.classList.remove('cutting');
  paint(oc, 'dawn', 'lapis', 7, heroSun());
  open.classList.add('landed');
}
async function arrival() {
  const id = ++run;
  open.classList.remove('landed');
  if (reduce || scrollY > innerHeight * .5) return land();
  cutting = true;
  let d = 620;
  for (const a of INTRO) {
    if (id !== run) return;
    paint(oc, a.scene, a.pal, a.seed);
    cutName.textContent = a.name; cutSig.innerHTML = sigil(a.name);
    cut.classList.add('show', 'snap'); void cut.offsetWidth; cut.classList.remove('snap');
    open.classList.remove('cutting'); void open.offsetWidth; open.classList.add('cutting');
    await sleep(d);
    d = Math.max(85, d * .84);
  }
  if (id === run) land();
}
const skip = () => { if (cutting) land(); };
['wheel', 'touchstart', 'keydown'].forEach(e => addEventListener(e, skip, { passive: true }));
$('#replay').addEventListener('click', () => { scrollTo({ top: 0, behavior: 'instant' }); arrival(); });

/* ---------- II. the crowd: scatter, conflict, then order ---------- */
const crowd = $('.crowd'), field = $('.crowd-field'), lines = $('.crowd-lines');
const CROWD = [
  ...['Claude Code', 'Codex', 'OpenCode', 'Antigravity', 'Gemini CLI', 'Cursor', 'Aider', 'Qwen Code', 'Goose', 'Cline'].map(n => ({ k: 'chip', n })),
  ...['haiku', 'sonnet', 'opus', 'gpt-5.6-luna', 'gpt-5.6-terra', 'big-pickle', 'llama', 'deepseek'].map(n => ({ k: 'model', n })),
  ...[['mac:~/shop', 'claude'], ['vps:~/api', 'codex'], ['mac:~/web', 'opencode'], ['mac:~/app', 'agy'], ['mac:~/shop', 'gemini'], ['vps:~/api', 'aider']].map(([w, c]) => ({ k: 'term', n: `you@${w} $ <b>${c}</b>` })),
  ...Array.from({ length: 8 }, () => ({ k: 'dot' })),
];
const CLAIMS = ['both editing orders.ts', 'both say "done"', 'nobody ran the tests'];
let items = [], claims = [], lineEls = [], conflicts = [];
function buildCrowd() {
  field.textContent = ''; lines.textContent = '';
  const small = innerWidth < 700, r = rng(42), W = field.clientWidth, H = field.clientHeight;
  if (!W || !H) return;
  const list = small ? CROWD.filter((_, i) => i % 2 === 0 || i < 6) : CROWD;
  const L = small ? 10 : parseFloat(getComputedStyle($('.crowd-copy')).left), band = small ? 64 : 74, placed = [];
  // scatter without overlaps, clear of the rail and of the sentence's band
  items = list.map(it => {
    const el = document.createElement('div');
    el.className = 'item ' + (it.k === 'model' ? 'chip' : it.k);
    el.innerHTML = it.k === 'chip' ? sigil(it.n) + it.n : it.k === 'model' ? `<small>model</small>${it.n}` : it.k === 'term' ? it.n : '';
    field.appendChild(el);
    const w = el.offsetWidth + 16, h = el.offsetHeight + 14;
    let x, y, free = false;
    for (let n = 0; n < 400 && !free; n++) {
      x = L + w / 2 + r() * Math.max(0, W - L - w - 10); y = 70 + h / 2 + r() * Math.max(0, H - 140 - h);
      if (Math.abs(y - H / 2) < band + h / 2) continue;
      free = !placed.some(q => Math.abs(q.x - x) < (q.w + w) / 2 && Math.abs(q.y - y) < (q.h + h) / 2);
    }
    if (!free) { el.remove(); return null; } // a short screen shows a smaller crowd, never an overlapping one
    placed.push({ x, y, w, h });
    return { el, k: it.k, sx: x / W * 100, sy: y / H * 100, t: r() * .5 };
  }).filter(Boolean);
  // ordered ranks: runtimes and a gold rule above the sentence, models and sessions below
  const PER = small ? { chip: 3, dot: 8, model: 3, term: 2 } : { chip: 5, dot: 8, model: 4, term: 3 };
  const GAP = small ? { chip: 31, dot: 9, model: 33, term: 46 } : { chip: 15, dot: 5, model: 16, term: 24 };
  const y = { top: 13, bottom: small ? 64 : 66 };
  for (const k of ['chip', 'dot', 'model', 'term']) {
    const group = items.filter(it => it.k === k), side = k === 'chip' || k === 'dot' ? 'top' : 'bottom';
    group.forEach((it, i) => {
      const row = Math.floor(i / PER[k]), col = i % PER[k], inRow = Math.min(PER[k], group.length - row * PER[k]);
      it.ox = 50 + (col - (inRow - 1) / 2) * GAP[k];
      it.oy = y[side] + row * 7.5;
    });
    y[side] += Math.ceil(group.length / PER[k]) * 7.5;
  }
  items.sort((a, b) => a.t - b.t).forEach((it, i) => it.t = (i / items.length) * .5);
  // conflicts only between neighbours on the same side of the sentence, so no line crosses it
  const chips = items.filter(it => it.k === 'chip'), used = new Set(), dist = (a, b) => Math.hypot((a.sx - b.sx) * W, (a.sy - b.sy) * H);
  conflicts = [];
  for (const a of chips) {
    if (conflicts.length === CLAIMS.length || used.has(a)) continue;
    const b = chips.filter(c => c !== a && !used.has(c) && (c.sy < 50) === (a.sy < 50)).sort((p, q) => dist(a, p) - dist(a, q))[0];
    if (b) { used.add(a).add(b); conflicts.push([a, b]); }
  }
  lineEls = conflicts.map(() => lines.appendChild(document.createElementNS('http://www.w3.org/2000/svg', 'line')));
  claims = conflicts.map((_, i) => { const el = document.createElement('span'); el.className = 'claim'; el.textContent = CLAIMS[i]; return field.appendChild(el); });
  crowdAt(crowd.parentNode._p || 0);
}
const SAY = $$('.say'), count = $('.crowd-count b'), SAY_AT = [0, .28, .55, .8];
function crowdAt(p) {
  const k = ease(clamp((p - .8) / .14)), conflict = p > .36 && p < .8;
  let shown = 0;
  items.forEach(it => {
    const on = p >= it.t; shown += on;
    it.el.classList.toggle('on', on);
    it.el.style.left = lerp(it.sx, it.ox, k) + '%';
    it.el.style.top = lerp(it.sy, it.oy, k) + '%';
  });
  conflicts.forEach(([A, B], i) => {
    const l = lineEls[i];
    l.setAttribute('x1', A.sx); l.setAttribute('y1', A.sy); l.setAttribute('x2', B.sx); l.setAttribute('y2', B.sy);
    l.classList.toggle('on', conflict);
    claims[i].style.left = (A.sx + B.sx) / 2 + '%'; claims[i].style.top = (A.sy + B.sy) / 2 + '%';
    claims[i].classList.toggle('on', conflict);
  });
  crowd.classList.toggle('ordered', k > .5);
  const idx = SAY_AT.findLastIndex(t => p >= t);
  SAY.forEach((s, i) => s.classList.toggle('on', i === idx));
  count.textContent = shown;
}

/* ---------- III. the lineage: one era at a time, the world dissolves between them ---------- */
const ERAS = [['babylon', 'amber'], ['rome', 'rose'], ['athens', 'ocean'], ['sui', 'teal'], ['carta', 'forest'], ['divan', 'dusk'], ['hall', 'steel'], ['network', 'lapis']];
const eraCv = $('#eraCanvas'), eraCtx = eraCv.getContext('2d'), eraEls = $$('.era'), tickEls = $$('.lin-ticks li');
const monument = () => innerWidth > 700 ? (innerWidth / innerHeight) * .25 : 0;
const eraImg = i => sceneImage(eraCtx, ERAS[i][0], ERAS[i][1], 31 + i, eraCv.width, eraCv.height, monument());
let eraOut = null, eraThr, eraLast = '';
function eraSetup() {
  const [W, H] = grid(eraCv);
  if (!W || !H) return;
  eraCv.width = W; eraCv.height = H;
  eraOut = eraCtx.createImageData(W, H); eraLast = '';
  // each pixel flips at its own moment: random grain plus a left-to-right sweep
  const r = rng(9); eraThr = new Float32Array(W * H);
  for (let y = 0; y < H; y++) for (let x = 0; x < W; x++) eraThr[y * W + x] = .55 * r() + .45 * (x / W);
  ERAS.forEach((_, i) => setTimeout(() => eraImg(i), 40 * i)); // warm the cache before the reader arrives
}
function lineageAt(p) {
  if (!eraOut) return;
  const f = p * (ERAS.length - 1), i = Math.min(ERAS.length - 2, Math.floor(f));
  const t = reduce ? Math.round(clamp(f - i)) : clamp((f - i - .3) / .4), key = i + ':' + t.toFixed(3);
  if (key !== eraLast) {
    eraLast = key;
    const A = new Uint32Array(eraImg(i).data.buffer), B = new Uint32Array(eraImg(i + 1).data.buffer), out = new Uint32Array(eraOut.data.buffer);
    for (let j = 0; j < out.length; j++) out[j] = eraThr[j] < t ? B[j] : A[j];
    eraCtx.putImageData(eraOut, 0, 0);
  }
  const on = Math.min(ERAS.length - 1, Math.round(f));
  eraEls.forEach((e, j) => e.classList.toggle('on', j === on));
  tickEls.forEach((e, j) => e.classList.toggle('on', j === on));
}

/* ---------- IV. the mandate: one step per stretch of scroll ---------- */
const steps = $$('.m-steps li'), frames = $$('.frame'), meter = $('.meter'), tok = $('.tok');
let lastStep = -1;
function mandateAt(p) {
  const f = clamp(p * 1.08 - .02) * steps.length, s = Math.min(steps.length - 1, Math.floor(f)), sub = s === 4 ? clamp(f - 4) : s > 4 ? 1 : 0;
  if (s !== lastStep) {
    steps.forEach((li, i) => { li.classList.toggle('on', i === s); li.classList.toggle('done', i < s); });
    frames.forEach((fr, i) => fr.classList.toggle('on', i === s));
    lastStep = s;
  }
  meter.style.setProperty('--sub', sub);
  tok.textContent = Math.round(sub * 35214).toLocaleString('en-US');
}

/* ---------- scroll engine: each pinned act publishes its own progress ---------- */
const ACTS = { crowd: crowdAt, lineage: lineageAt, mandate: mandateAt };
const pins = $$('.pin');
let ticking = false;
function tick() {
  ticking = false;
  const vh = innerHeight;
  for (const s of pins) {
    const r = s.getBoundingClientRect();
    if (r.bottom < -vh || r.top > vh * 2) continue;
    const p = clamp(-r.top / (r.height - vh));
    if (s._p === p) continue;
    s._p = p; s.style.setProperty('--p', p);
    ACTS[s.id]?.(p);
  }
  document.body.classList.toggle('past-open', scrollY > vh * .6);
  railAt();
}
addEventListener('scroll', () => { if (!ticking) { ticking = true; requestAnimationFrame(tick); } }, { passive: true });

// rail: the chapter that holds the middle of the screen
const railLinks = $$('.rail a'), chapters = railLinks.map(a => $(a.hash));
function railAt() {
  let on = -1;
  chapters.forEach((c, i) => { if (c.getBoundingClientRect().top <= innerHeight / 2) on = i; });
  railLinks.forEach((a, i) => a.classList.toggle('on', i === on));
  document.body.classList.toggle('at-end', $('.end').getBoundingClientRect().top < innerHeight * .6);
}

/* ---------- static worlds ---------- */
function paintStatics() {
  paint($('#qCanvas'), 'night', 'night', 3);
  if (endDone) endShow(); // a resize mid-animation (a phone's URL bar) must not cut it short
  if (open.classList.contains('landed')) paint(oc, 'dawn', 'lapis', 7, heroSun());
}

/* ---------- ending: pixels drift in to build the world, then the name is born from its centre ---------- */
const end = $('.end'), endCv = $('#endCanvas'), endMark = $('.end-mark');
let endDone = false, endRaf = 0;
const u32 = ([r, g, b]) => (255 << 24 | b << 16 | g << 8 | r) >>> 0;
function endCompose() {
  const [W, H] = grid(endCv), fr = end.getBoundingClientRect();
  if (!W || !H || !fr.width) return null;
  endCv.width = W; endCv.height = H;
  const ctx = endCv.getContext('2d'), BG = u32(rgb(PAL.lapis[0])), WHITE = 0xffffffff;
  const final = new ImageData(new Uint8ClampedArray(sceneImage(ctx, 'network', 'lapis', 19, W, H).data), W, H), f = new Uint32Array(final.data.buffer);
  // set the name at grid resolution exactly where the (transparent) HTML mark sits
  const m = document.createElement('canvas'); m.width = W; m.height = H;
  const mc = m.getContext('2d'), r = endMark.getBoundingClientRect(), sx = W / fr.width, sy = H / fr.height;
  mc.font = `${parseFloat(getComputedStyle(endMark).fontSize) * sx}px "Libre Caslon Display", Georgia, serif`;
  mc.textAlign = 'center'; mc.textBaseline = 'middle'; mc.fillStyle = '#fff';
  mc.fillText('Intentocracy', (r.left - fr.left + r.width / 2) * sx, (r.top - fr.top + r.height / 2) * sy);
  const ink = mc.getImageData(0, 0, W, H).data, isInk = i => ink[i * 4 + 3] > 127;
  for (let y = 0; y < H; y++) for (let x = 0; x < W; x++) {
    const i = y * W + x;
    if (isInk(i)) f[i] = WHITE;
    else if ((x > 0 && isInk(i - 1)) || (x < W - 1 && isInk(i + 1)) || (y > 0 && isInk(i - W)) || (y < H - 1 && isInk(i + W))) f[i] = BG; // a dark rim keeps the name legible
  }
  // one particle per lit pixel: [startX, startY, target index, delay ms, duration ms, wobble]
  const rnd = rng(77), cx = W / 2, cy = H * .45, P = [];
  for (let i = 0; i < f.length; i++) {
    if (f[i] === BG) continue;
    const word = f[i] === WHITE, tx = i % W;
    P.push(word ? cx + (rnd() - .5) * 8 : rnd() * W, word ? cy + (rnd() - .5) * 8 : rnd() * H, i,
      word ? 1600 + rnd() * 1100 + (tx / W) * 900 : rnd() * 2200, 1500 + rnd() * 900, (rnd() - .5) * .35);
  }
  return { W, H, BG, f, final, P: Float32Array.from(P), ctx };
}
function endShow() {
  cancelAnimationFrame(endRaf);
  const S = endCompose();
  if (S) S.ctx.putImageData(S.final, 0, 0);
  end.classList.add('assembled'); endDone = true;
}
function endPlay() {
  const S = endCompose();
  if (!S) return;
  if (reduce) return endShow();
  const { W, H, BG, f, P, ctx } = S, frame = new ImageData(W, H), out = new Uint32Array(frame.data.buffer), t0 = performance.now();
  const [br, bg, bb] = rgb(PAL.lapis[0]);
  const step = now => {
    const t = now - t0;
    let done = true;
    out.fill(BG);
    for (let o = 0; o < P.length; o += 6) {
      const u = (t - P[o + 3]) / P[o + 4];
      if (u < 1) done = false;
      if (u < -.25) continue;
      const ti = P[o + 2], tx = ti % W, ty = (ti / W) | 0, e = ease(clamp(u)), a = clamp((u + .25) / .75);
      const dx = tx - P[o], dy = ty - P[o + 1], w = Math.sin(Math.PI * e) * P[o + 5];
      const x = Math.round(P[o] + dx * e - dy * w), y = Math.round(P[o + 1] + dy * e + dx * w);
      if (x < 0 || y < 0 || x >= W || y >= H) continue;
      const c = f[ti]; // fade in from the background colour
      out[y * W + x] = u32([br + ((c & 255) - br) * a, bg + ((c >> 8 & 255) - bg) * a, bb + ((c >> 16 & 255) - bb) * a]);
    }
    ctx.putImageData(frame, 0, 0);
    if (done) { ctx.putImageData(S.final, 0, 0); end.classList.add('assembled'); endDone = true; }
    else endRaf = requestAnimationFrame(step);
  };
  endRaf = requestAnimationFrame(step);
}
endMark.classList.add('ghost');
new IntersectionObserver(([e], ob) => {
  if (!e.isIntersecting) return;
  ob.disconnect();
  (document.fonts ? document.fonts.ready : Promise.resolve()).then(endPlay);
}, { threshold: .35 }).observe(end);

/* ---------- petition: no backend, the mail app carries it ---------- */
$('#petitionForm').addEventListener('submit', e => {
  e.preventDefault();
  const f = e.target, msg = $('.form-msg'), d = new FormData(f);
  const name = (d.get('name') || '').trim(), email = (d.get('email') || '').trim();
  if (!name || !f.email.checkValidity() || !email) {
    msg.textContent = !name ? 'Add your name so we know who is petitioning.' : 'Add an email address we can answer.';
    msg.classList.add('err'); (!name ? f.name : f.email).focus(); return;
  }
  msg.classList.remove('err');
  const body = `Name: ${name}\nEmail: ${email}\nAgents I run: ${d.getAll('agents').join(', ') || '-'}\n\nWhat they should do for me:\n${(d.get('intent') || '').trim() || '-'}`;
  location.href = `mailto:hello@intentocracy.com?subject=${encodeURIComponent('Petition for access: ' + name)}&body=${encodeURIComponent(body)}`;
  msg.textContent = 'Your mail app should open with the petition. If it does not, write to hello@intentocracy.com.';
});

/* ---------- boot ---------- */
let rt;
addEventListener('resize', () => { clearTimeout(rt); rt = setTimeout(() => { buildCrowd(); eraSetup(); paintStatics(); pins.forEach(s => s._p = -1); tick(); }, 150); });
buildCrowd(); eraSetup(); paintStatics(); tick();
document.fonts?.ready.then(() => { buildCrowd(); pins.forEach(s => s._p = -1); tick(); });
arrival();
})();
