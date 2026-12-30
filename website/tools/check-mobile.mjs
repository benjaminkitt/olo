#!/usr/bin/env node
// The page and its User's Guide on phones, tablets and desktops, checked in
// a headless Chrome: nothing wider than the screen (a phone lays a page out
// as wide as the widest thing on it, so one list too wide put the looks past
// Classic and Deskbar off an iPhone's edge), nothing out of its window or
// its view, every picture there (loaded, drawn at its own size, in the mode
// the page is in, a background one decoding), every control in a finger's
// reach on a touch screen, and no error or failed request: in light, dark
// and night, at each size, and in each state (Deskbar by itself and by its
// button, its foot in reach; every menu, over its neighbors and fitted
// again when the screen turns; every look and icon set, each icon its own;
// Two Readers' tree; each of the plate's notes tapped, its own balloon;
// every app's Get Info, the app tapped; Agent view; every page the guide
// says it has and a picture seen whole, fitted; the looks and icon sets
// with the page's :has() rules taken out, as an older Safari reads it; and
// the guide's own page). Before Chrome, from the files: every file the page
// and the guide name is there, each picture's files at its own size (1x as
// its <img> says, 2x twice that), every drawing with its viewBox and nothing
// outside it, and no picture's address through a custom property (an
// engine that can't read the var() in an image-set() can't fall back from
// it: WebKit drew nothing), each image-set()'s fallbacks naming its own
// pictures. It serves what a deploy serves of website/, on a free port of
// 127.0.0.1, and drives Chrome over its DevTools protocol (Node 22 or later:
// its WebSocket, every command with a deadline); it opens no window anywhere.
//
//   node website/tools/check-mobile.mjs [--quick] [--only 390x844,1440x900] [--jobs N]
//
// --quick: an iPhone 15 and a desktop only. --jobs: sizes and looks at once
// (each a tab of its own; 6 by default). Chrome: $CHROME, else Playwright's
// chrome-headless-shell, else chromium, chromium-browser or google-chrome on
// the PATH. Its profile is a folder of its own in /var/tmp, removed once
// Chrome (and everything it started) has gone. Prints a PASS or FAIL for
// each check, with what failed and where, and exits 1 if any failed, 2 if
// it was asked for a size it hasn't.
import { spawn, execFileSync } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const SITE = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const ASSETS = path.join(SITE, "assets");
const args = process.argv.slice(2);
const opt = (name) => (args.includes(name) ? args[args.indexOf(name) + 1] || "" : null);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// ---------------------------------------------------------------- the sizes
// A phone, a tablet and a desktop as their browsers give a page: in points,
// at the screen's density, a phone and a tablet with touch and the
// viewport's meta tag heeded (mobile), so a page wider than the screen is
// laid out wider, as Safari lays it out.
const SIZES = [
  { w: 320, h: 568, dpr: 2, mobile: true },    // iPhone SE (first), the narrowest
  { w: 375, h: 667, dpr: 2, mobile: true },    // iPhone SE, 13 mini
  { w: 390, h: 844, dpr: 3, mobile: true },    // iPhone 15, 16
  { w: 430, h: 932, dpr: 3, mobile: true },    // iPhone 15 and 16 Pro Max
  { w: 568, h: 320, dpr: 2, mobile: true },    // iPhone SE (first), on its side: the shortest
  { w: 667, h: 375, dpr: 2, mobile: true },    // iPhone SE, on its side
  { w: 844, h: 390, dpr: 3, mobile: true },    // iPhone 15, on its side
  { w: 768, h: 1024, dpr: 2, mobile: true },   // iPad mini
  { w: 1024, h: 768, dpr: 2, mobile: true },   // iPad mini, on its side
  { w: 900, h: 700, dpr: 1, mobile: false },   // a narrow desktop window: the windows' three columns at their narrowest
  { w: 1280, h: 800, dpr: 2, mobile: false },  // the smallest screen Olo is made for
  { w: 1440, h: 900, dpr: 2, mobile: false },
];
const THEMES = ["light", "dark", "night"];
const sizeName = (s) => `${s.w}x${s.h}`;
let sizes = SIZES;
if (args.includes("--quick")) sizes = SIZES.filter((s) => ["390x844", "1440x900"].includes(sizeName(s)));
const ONLY = opt("--only");
if (ONLY !== null) {
  const want = ONLY.split(",").filter(Boolean), bad = want.filter((n) => !SIZES.some((s) => sizeName(s) === n));
  if (bad.length || !want.length) { console.error(bad.length ? `no such size: ${bad.join(", ")} (it has ${SIZES.map(sizeName).join(", ")})` : "--only names no size"); process.exit(2); }
  sizes = SIZES.filter((s) => want.includes(sizeName(s)));
}
const JOBS = Math.max(1, +(opt("--jobs") || 6) || 6);

// (Each printed as it comes, a job's as the job ends: a run stopped by its
// deadline keeps what it found.)
const results = [];
const report = (ok, label, problems = []) => {
  const uniq = [...new Set(problems)];
  const line = `${ok ? "PASS" : "FAIL"} ${label}` + (ok ? "" : uniq.slice(0, 10).map((p) => "\n       " + p).join("") + (uniq.length > 10 ? `\n       … and ${uniq.length - 10} more` : ""));
  results.push(line);
  console.log(line);
};
const check = (label, problems) => report(!problems.length, label, problems);

// ---------------------------------------------------------------- from the files
const read = (f) => fs.readFileSync(f, "utf8");
const rel = (f) => path.relative(SITE, f);
const page = read(path.join(SITE, "index.html")), guide = read(path.join(ASSETS, "manual.html"));
const isLocal = (u) => u && !/^(?:[a-z][a-z0-9+.-]*:|#|\/\/)/i.test(u);
const onDisk = (from, u) => path.join(path.dirname(from), decodeURIComponent(u.split(/[?#]/)[0]));
const candidates = (srcset) => srcset.split(",").map((c) => c.trim().split(/\s+/)).filter((c) => c[0]).map(([u, d]) => ({ u, d: d || "1x" }));

// Every file a page, a stylesheet or a script names: [the file it is named in, the file named].
function named() {
  const out = [];
  for (const [file, src] of [[path.join(SITE, "index.html"), page], [path.join(ASSETS, "manual.html"), guide]]) {
    for (const m of src.matchAll(/\s(src|href|srcset|content)="([^"]*)"/g)) {
      const [, attr, v] = m;
      if (attr === "srcset") { for (const c of candidates(v)) if (isLocal(c.u)) out.push([file, onDisk(file, c.u)]); continue; }
      if (attr === "content" && !/^[\w./-]+\.(?:webp|png|svg|jpe?g|ico)$/.test(v)) continue;
      if (isLocal(v)) out.push([file, onDisk(file, v)]);
    }
  }
  for (const f of ["site.css", "manual.css"].map((n) => path.join(ASSETS, n))) {
    for (const m of read(f).replace(/\/\*[\s\S]*?\*\//g, "").matchAll(/url\(\s*["']?([^"')]+)["']?\s*\)/g)) if (isLocal(m[1])) out.push([f, onDisk(f, m[1])]);
  }
  // What the scripts ask for, from the page's own place: the guide's two
  // files, its Markdown, and each app's Get Info picture (site.js's showApp:
  // assets/img/app-NAME-light|dark-1x|2x.webp).
  for (const f of ["site.js", "manual.js"].map((n) => path.join(ASSETS, n))) {
    for (const m of read(f).matchAll(/"(assets\/[\w./-]+\.(?:html|css|md|webp|svg))"/g)) out.push([f, path.join(SITE, m[1])]);
  }
  for (const m of page.matchAll(/data-app="([\w-]+)"/g)) for (const mode of ["light", "dark"]) for (const d of [1, 2]) out.push([path.join(ASSETS, "site.js"), path.join(ASSETS, "img", `app-${m[1]}-${mode}-${d}x.webp`)]);
  return out;
}

// A picture's size in pixels, from its header: WebP (lossy, lossless and
// extended) and PNG; null for anything else, or a file too short to say.
function sizeOf(f) {
  const b = fs.readFileSync(f);
  if (b.length >= 30 && b.toString("ascii", 0, 4) === "RIFF" && b.toString("ascii", 8, 12) === "WEBP") {
    const kind = b.toString("ascii", 12, 16);
    if (kind === "VP8 ") return [b.readUInt16LE(26) & 0x3fff, b.readUInt16LE(28) & 0x3fff];
    if (kind === "VP8L") { const v = b.readUInt32LE(21); return [(v & 0x3fff) + 1, ((v >> 14) & 0x3fff) + 1]; }
    if (kind === "VP8X") return [b.readUIntLE(24, 3) + 1, b.readUIntLE(27, 3) + 1];
  }
  if (b.length >= 24 && b.readUInt32BE(0) === 0x89504e47) return [b.readUInt32BE(16), b.readUInt32BE(20)];
  return null;
}

// Each picture's files at its own size: a density candidate n times the
// size its <img> says (its width and height attributes), a width candidate
// as wide as it says; Get Info's at the app's data-w and data-h; an icon
// set's strip sixteen 64-point icons long. (That each is drawn at that size
// in the page, a figure at its --w and --h too, the browser checks: below.)
function sizes1to1() {
  const out = [], want = (f, w, h, from) => {
    if (!fs.existsSync(f)) return;
    const s = sizeOf(f);
    if (!s) out.push(`${rel(f)}: can't read its size`);
    else if ((w && s[0] !== w) || (h && s[1] !== h)) out.push(`${rel(f)} is ${s[0]}x${s[1]}, ${from} wants ${w || s[0]}x${h || s[1]}`);
  };
  for (const [file, src] of [[path.join(SITE, "index.html"), page], [path.join(ASSETS, "manual.html"), guide]]) {
    for (const m of src.matchAll(/<img\b[^>]*>/g)) {
      const tag = m[0], at = (a) => (tag.match(new RegExp(`\\s${a}="([^"]*)"`)) || [])[1];
      const w = +at("width"), h = +at("height"), srcset = at("srcset");
      if (!srcset || !w || !h) continue;
      for (const c of candidates(srcset)) {
        if (!isLocal(c.u)) continue;
        const f = onDisk(file, c.u), n = parseFloat(c.d);
        if (c.d.endsWith("x")) want(f, Math.round(w * n), Math.round(h * n), `${rel(file)}'s ${w}x${h} at ${c.d}`);
        else if (c.d.endsWith("w")) want(f, n, Math.round((n * h) / w), `${rel(file)}'s ${c.d} candidate`);
      }
    }
  }
  for (const m of page.matchAll(/data-app="([\w-]+)" data-w="(\d+)" data-h="(\d+)"/g)) {
    for (const mode of ["light", "dark"]) for (const d of [1, 2]) want(path.join(ASSETS, "img", `app-${m[1]}-${mode}-${d}x.webp`), +m[2] * d, +m[3] * d, `Get Info for ${m[1]} (${m[2]}x${m[3]}) at ${d}x`);
  }
  for (const f of fs.readdirSync(path.join(ASSETS, "img")).filter((n) => /^iconset-[\w-]+-[12]x\.webp$/.test(n))) {
    const d = +f.match(/-([12])x\.webp$/)[1];
    want(path.join(ASSETS, "img", f), 1024 * d, 64 * d, `the icon sets' strip at ${d}x`);
  }
  for (const f of fs.readdirSync(path.join(ASSETS, "img")).filter((n) => /^wall-dunes-(?:dark-)?\d+\.webp$/.test(n))) want(path.join(ASSETS, "img", f), +f.match(/(\d+)\.webp$/)[1], 0, "its name");
  return out;
}

// A drawing an <img> can show anywhere: its own namespace, a viewBox of a
// size (its shape, where the page gives it only a width), whole, and
// nothing it points at outside itself.
function drawings() {
  const out = [];
  for (const dir of ["icons", "brand"]) {
    for (const n of fs.readdirSync(path.join(ASSETS, dir)).filter((n) => n.endsWith(".svg"))) {
      const f = path.join(ASSETS, dir, n), s = read(f).trim(), root = s.match(/^(?:<\?xml[^>]*>\s*)?<svg\b([^>]*)>/);
      if (!root) { out.push(`${rel(f)}: no <svg> at its start`); continue; }
      if (!/\sxmlns="http:\/\/www\.w3\.org\/2000\/svg"/.test(root[1])) out.push(`${rel(f)}: no SVG namespace (an <img> shows nothing without it)`);
      const vb = (root[1].match(/\sviewBox="([^"]*)"/) || [])[1], v = vb ? vb.trim().split(/[\s,]+/).map(Number) : [];
      if (v.length !== 4 || v.some((x) => !Number.isFinite(x)) || v[2] <= 0 || v[3] <= 0) out.push(`${rel(f)}: no viewBox of a size (${vb})`);
      if (!s.endsWith("</svg>")) out.push(`${rel(f)}: cut off (no </svg> at its end)`);
      for (const m of s.matchAll(/\s(?:xlink:)?href="([^"]*)"/g)) if (!/^(?:#|data:)/.test(m[1])) out.push(`${rel(f)}: points outside itself (${m[1]})`);
      for (const m of s.matchAll(/url\(\s*["']?([^"')]*)/g)) if (!/^(?:#|data:)/.test(m[1])) out.push(`${rel(f)}: points outside itself (url(${m[1]}))`);
    }
  }
  return out;
}

// A stylesheet's declarations, block by block (the innermost braces), with
// their lines; a value's own semicolons (in quotes or brackets) kept.
function blocks(f) {
  const src = read(f).replace(/\/\*[\s\S]*?\*\//g, (c) => c.replace(/[^\n]/g, " "));
  const lineAt = (i) => src.slice(0, i).split("\n").length, out = [];
  for (const m of src.matchAll(/\{([^{}]*)\}/g)) {
    const decls = [];
    let depth = 0, q = "", start = 0;
    const body = m[1], at = m.index + 1;
    const take = (end) => { const d = body.slice(start, end), c = d.indexOf(":"); if (c > 0) decls.push({ prop: d.slice(0, c).trim().toLowerCase(), val: d.slice(c + 1).trim(), line: lineAt(at + start + d.search(/\S|$/)) }); start = end + 1; };
    for (let i = 0; i < body.length; i++) {
      const ch = body[i];
      if (q) { if (ch === q && body[i - 1] !== "\\") q = ""; continue; }
      if (ch === '"' || ch === "'") q = ch;
      else if (ch === "(") depth++;
      else if (ch === ")") depth--;
      else if (ch === ";" && !depth) take(i);
    }
    take(body.length);
    out.push(decls);
  }
  return out;
}
// Every picture's address written out where it is drawn: no url() in a
// custom property, no var() in an image-set(), and before each image-set()
// a plain url() and a -webkit-image-set() of the same property, so an
// engine that can't read the later keeps the earlier (Safari read only
// -webkit-image-set() for years): the plain one the image-set()'s 1x, the
// prefixed one its every candidate, so what an older engine draws is the
// same picture (never a light one under a dark rule, or another set's).
function engines() {
  const out = [], cands = (v) => [...v.matchAll(/url\(\s*["']?([^"')]+)["']?\s*\)\s*([\d.]+(?:x|dppx))/g)].map((m) => `${m[1]} ${m[2]}`);
  for (const f of ["site.css", "manual.css"].map((n) => path.join(ASSETS, n))) {
    for (const decls of blocks(f)) {
      decls.forEach((d, i) => {
        const where = `${rel(f)}:${d.line}`;
        if (d.prop.startsWith("--") && /url\(/i.test(d.val)) out.push(`${where}: ${d.prop} carries a url() (a var() of it can't fall back)`);
        if (!/image-set\(/i.test(d.val)) return;
        if (/var\(/i.test(d.val)) out.push(`${where}: a var() in ${d.prop}'s image-set()`);
        if (/(?:^|[^-\w])image-set\(/i.test(d.val)) {
          const same = decls.slice(0, i).filter((x) => x.prop === d.prop || (d.prop === "background-image" && x.prop === "background"));
          const plain = same.filter((x) => /url\(/i.test(x.val) && !/image-set\(/i.test(x.val)).pop(), webkit = same.filter((x) => /-webkit-image-set\(/i.test(x.val)).pop();
          const one = cands(d.val).find((c) => / 1(?:x|dppx)$/.test(c));
          if (!plain) out.push(`${where}: no plain url() before ${d.prop}'s image-set()`);
          else { const u = (plain.val.match(/url\(\s*["']?([^"')]+)/) || [])[1]; if (!one || !one.startsWith(u + " ")) out.push(`${where}: the plain url() before it (${u}) isn't its image-set()'s 1x (${one})`); }
          if (!webkit) out.push(`${where}: no -webkit-image-set() before ${d.prop}'s image-set()`);
          else if (cands(webkit.val).join() !== cands(d.val).join()) out.push(`${where}: the -webkit-image-set() before it names other pictures (${cands(webkit.val).join(", ")})`);
        }
      });
    }
  }
  return out;
}

const missing = [...new Map(named().map(([from, f]) => [f, from])).entries()].filter(([f]) => !fs.existsSync(f)).map(([f, from]) => `${rel(f)} (named in ${rel(from)})`);
check(`[files] every file the page and the guide name is there (${new Set(named().map(([, f]) => f)).size} files)`, missing);
check("[files] each picture's files at its own size: 1x as the page draws it, 2x twice that", sizes1to1());
check("[files] every drawing has its namespace and a viewBox, is whole, and points at nothing outside itself", drawings());
check("[files] every picture's address written out where it is drawn: no var() in image-set(), no url() in a custom property, a url() and -webkit-image-set() of the same pictures before each image-set()", engines());

// ---------------------------------------------------------------- the site, served
// What a deploy serves and nothing else (tools/deploy-website.sh stages
// index.html, index.md, llms.txt and assets/): never the account file
// beside them, the tools or the README.
const TYPES = { ".html": "text/html; charset=utf-8", ".css": "text/css", ".js": "text/javascript", ".svg": "image/svg+xml",
  ".webp": "image/webp", ".png": "image/png", ".woff2": "font/woff2", ".md": "text/markdown; charset=utf-8", ".txt": "text/plain; charset=utf-8", ".json": "application/json" };
const SERVED = new Set(["index.html", "index.md", "llms.txt"]);
const server = http.createServer((q, r) => {
  let p = decodeURIComponent(new URL(q.url, "http://x").pathname);
  if (p.endsWith("/")) p += "index.html";
  const f = path.join(SITE, path.normalize(p)), within = path.relative(SITE, f);
  const ok = !within.startsWith("..") && (SERVED.has(within) || within.startsWith("assets" + path.sep));
  if (!ok || !fs.existsSync(f) || fs.statSync(f).isDirectory()) { r.writeHead(404); r.end("not here"); return; }
  r.writeHead(200, { "Content-Type": TYPES[path.extname(f)] || "application/octet-stream", "Cache-Control": "no-store" });
  fs.createReadStream(f).pipe(r);
});

// ---------------------------------------------------------------- measured in the page
// What a size and a look must hold to: what is wrong, and every background
// picture's addresses. What can be seen of a thing across is its box cut by
// every box round it that clips across, scrolling or hiding (html's and
// body's are the screen's, and a fixed thing or a window in the top layer is
// cut by nothing round it): none of that may be off the screen, nor outside
// the window it is in (inside its frame) or the sunken view (an open menu
// may pass its window, as Olo's do; a window's tab and menu bar are on its
// frame, outside its inside). What of
// it could ever be seen is its box cut only by the boxes that hide, up to
// the first that scrolls (that one can be scrolled to it, and what hides
// round it cuts only the scroller): a picture shown must keep some.
const AUDIT = `((W) => {
  const out = [], clips = new Map(), styles = new Map();
  const st = (e) => { let s = styles.get(e); if (!s) styles.set(e, (s = getComputedStyle(e))); return s; };
  const nameOf = (e) => { const t = e.tagName.toLowerCase(); if (e.id) return t + '#' + e.id; const c = typeof e.className === 'string' ? e.className.trim().split(/\\s+/).filter(Boolean).slice(0, 2) : []; return t + (c.length ? '.' + c.join('.') : ''); };
  const where = (e) => { const p = []; for (let x = e; x && x !== document.body && p.length < 4; x = x.parentElement) { p.unshift(nameOf(x)); if (x.id) break; } return p.join(' > '); };
  const shown = (e) => e.getClientRects().length > 0 && st(e).visibility !== 'hidden';
  const top = (e) => st(e).position === 'fixed' || (e.tagName === 'DIALOG' && e.open);
  const hides = (v) => v === 'hidden' || v === 'clip';
  const clipOf = (a) => {
    if (clips.has(a)) return clips.get(a);
    const s = st(a), x = s.overflowX !== 'visible', y = s.overflowY !== 'visible';
    const c = x || y ? { x, y, hx: hides(s.overflowX), hy: hides(s.overflowY), r: a.getBoundingClientRect() } : null;
    clips.set(a, c); return c;
  };
  const seen = (e) => {
    const r = e.getBoundingClientRect(); let l = r.left, rt = r.right, hl = r.left, hr = r.right, ht = r.top, hb = r.bottom, sx = false, sy = false;
    if (!top(e)) for (let a = e.parentElement; a && a !== document.body && a !== document.documentElement; a = a.parentElement) {
      const c = clipOf(a);
      if (c) {
        if (c.x) { l = Math.max(l, c.r.left); rt = Math.min(rt, c.r.right); }
        if (c.hx && !sx) { hl = Math.max(hl, c.r.left); hr = Math.min(hr, c.r.right); }
        if (c.hy && !sy) { ht = Math.max(ht, c.r.top); hb = Math.min(hb, c.r.bottom); }
        if (c.x && !c.hx) sx = true;
        if (c.y && !c.hy) sy = true;
      }
      if (top(a)) break;
    }
    return { l, r: rt, w: rt - l, kept: hr - hl >= 1 && hb - ht >= 1 };
  };
  const px = (s) => Math.round(s.l) + '..' + Math.round(s.r);
  if (innerWidth !== W) out.push('laid out ' + innerWidth + ' points wide on a ' + W + '-point screen (something on it is wider than the screen)');
  if (document.documentElement.scrollWidth > innerWidth) out.push('scrolls sideways: ' + document.documentElement.scrollWidth + ' points wide');
  const els = [...document.querySelectorAll('body *')], live = [];
  for (const e of els) {
    if (!shown(e)) continue;
    const r = e.getBoundingClientRect(); if (r.width < 0.5 || r.height < 0.5) continue;
    const s = seen(e); if (s.w < 0.5 || !s.kept) continue;
    live.push([e, s]);
  }
  const off = new Set(), seenOf = new Map(live);
  for (const [e, s] of live) if (s.l < -0.5 || s.r > W + 0.5) { off.add(e); if (!off.has(e.parentElement)) out.push('off the screen at ' + px(s) + ': ' + where(e)); }
  for (const f of document.querySelectorAll('.win > .win-body, .view')) {
    if (!seenOf.has(f)) continue;
    const fr = f.getBoundingClientRect(), kind = f.classList.contains('win-body') ? 'window' : 'view', outside = new Set();
    for (const e of f.querySelectorAll('*')) {
      const s = seenOf.get(e); if (!s || off.has(e)) continue;
      const pass = e.closest('.menu-list'); if (pass && f.contains(pass)) continue;
      if (s.l < fr.left - 0.5 || s.r > fr.right + 0.5) { outside.add(e); if (!outside.has(e.parentElement)) out.push('out of its ' + kind + ' (' + Math.round(fr.left) + '..' + Math.round(fr.right) + ') at ' + px(s) + ': ' + where(e) + ' in ' + where(f.closest('.win') || f)); }
    }
  }
  for (const i of document.images) {
    if (!shown(i) || (!i.getAttribute('src') && !i.getAttribute('srcset'))) continue;
    const r = i.getBoundingClientRect(), s = seen(i), src = (i.currentSrc || i.src).replace(location.origin + '/', '');
    if (!i.complete || !i.naturalWidth) out.push('picture not there: ' + src + ' in ' + where(i.parentElement));
    else if (r.width < 1 || r.height < 1) out.push('picture drawn at ' + r.width + 'x' + r.height + ': ' + src);
    else if (!s.kept) out.push('picture cut away whole: ' + src + ' in ' + where(i.parentElement));
    // At its own size, as its well (a picture's .shot, Get Info's, a guide
    // figure's .fig-pic) says in its --w and --h: never scaled, whatever is cut.
    const well = i.closest('.shot, .ai-shot, .fig-pic');
    if (well && i.complete && i.naturalWidth) {
      const ws = st(well), w = parseFloat(ws.getPropertyValue('--w')), h = parseFloat(ws.getPropertyValue('--h'));
      if (w && h && (Math.abs(r.width - w) > 0.5 || Math.abs(r.height - h) > 0.5)) out.push('picture not at its own size: ' + src + ' drawn ' + Math.round(r.width) + 'x' + Math.round(r.height) + ' where its well says ' + w + 'x' + h);
    }
  }
  const bgs = new Map();
  for (const [e] of live) {
    const bi = st(e).backgroundImage; if (!bi || bi.indexOf('url(') < 0) continue;
    const urls = [...bi.matchAll(/url\\("?([^")]*)"?\\)/g)].map((m) => m[1]).filter((u) => !u.startsWith('data:'));
    if (urls.length && !bgs.has(urls.join(' '))) bgs.set(urls.join(' '), { at: where(e), urls });
  }
  return { out, bgs: [...bgs.values()] };
})`;
// The guide open, its book built, and the pages shown (as check-manual.mjs reads them).
const OPENED = "document.querySelector('#manual').open && document.querySelector('#manual .book') && !document.querySelector('#manual').dataset.state";
const SHOWN = "[...document.querySelectorAll('#manual .page')].filter(p => !p.hidden).map(p => +p.dataset.page)";
const TURNING = "document.querySelector('#manual .page.is-turning, #manual .page.is-under')";
// Every picture shown, come (a lazy one too, once near).
const PICTURES_IN = "[...document.images].filter(i => i.getClientRects().length && (i.getAttribute('src') || i.getAttribute('srcset'))).every(i => i.complete)";
// Within a finger's reach on a touch screen: a tap on a control's middle,
// D points above it and below it, and just inside each of its edges (those
// it shares with a neighbor too), brought to the middle of the screen (a
// tap is on the screen: one by its top edge is tapped there), lands on it,
// its own reach or what is in it, and on nothing over it.
const REACH = `((controls) => {
  const out = [];
  for (const [sel, d, need] of controls) {
   let seen = 0;
   for (const e of document.querySelectorAll(sel)) {
    if (!e.getClientRects().length) continue;
    seen++;
    e.scrollIntoView({ block: 'center', behavior: 'instant' });
    const own = e.closest('a, button, label, summary') || e, r = e.getBoundingClientRect(), x = r.left + r.width / 2, y = r.top + r.height / 2;
    for (const [px, py, how] of [[x, y, 'on the middle of'], [x, y - d, d + ' points above the middle of'], [x, y + d, d + ' points below the middle of'], [r.left + 1, y, 'just inside the left edge of'], [r.right - 1, y, 'just inside the right edge of']]) {
      const hit = document.elementFromPoint(px, Math.min(Math.max(py, 1), innerHeight - 1));
      if (!hit || !own.contains(hit)) out.push('a tap ' + how + ' ' + sel + ' "' + (own.textContent.trim() || own.getAttribute('aria-label') || '').slice(0, 40) + '" (' + Math.round(r.width) + 'x' + Math.round(r.height) + ') lands on ' + (hit ? hit.tagName.toLowerCase() + (hit.className && typeof hit.className === 'string' ? '.' + hit.className.trim().split(/\\s+/).join('.') : '') + (hit.closest('a, button, label') && hit.closest('a, button, label') !== own ? ' "' + hit.closest('a, button, label').textContent.trim().slice(0, 30) + '"' : '') : 'nothing'));
    }
   }
   if (need && !seen) out.push('no ' + sel + ' to be seen, where there should be');
  }
  return out;
})`;
// (Each to be seen as well: a control gone from sight fails, not passes.)
const FINGER = [[".hero-actions .button", 21, 1], [".sec .menu-title", 21, 1], [".xray-switch button", 21, 1], ["#app-icons button", 21, 1], [".looks-pick label", 21, 1],
  ["details.more summary", 21, 1], [".get-button .button", 21, 1], [".install-cmd .copy", 21, 1], [".about-links .button", 21, 1], [".db-fold", 21, 1], [".note b", 12, 1]];

// ---------------------------------------------------------------- Chrome
function findChrome() {
  if (process.env.CHROME) return process.env.CHROME;
  const pw = path.join(os.homedir(), ".cache", "ms-playwright");
  if (fs.existsSync(pw)) {
    for (const d of fs.readdirSync(pw).filter((d) => d.startsWith("chromium_headless_shell")).sort().reverse()) {
      const f = path.join(pw, d, "chrome-headless-shell-linux64", "chrome-headless-shell");
      if (fs.existsSync(f)) return f;
    }
  }
  for (const c of ["chromium", "chromium-browser", "google-chrome"]) {
    try { return execFileSync("sh", ["-c", `command -v ${c}`]).toString().trim(); } catch {}
  }
  console.error("no Chrome: set CHROME to a Chrome, Chromium or chrome-headless-shell");
  process.exit(2);
}
const CHROME = findChrome();
// (On disk, never /tmp: that is memory.)
let profile;
try { profile = fs.mkdtempSync("/var/tmp/olo-check-mobile-"); }
catch (e) { console.error(`can't make Chrome's profile in /var/tmp: ${e.message}`); process.exit(2); }
await new Promise((ok) => server.listen(0, "127.0.0.1", ok));
const BASE = `http://127.0.0.1:${server.address().port}/`;
const env = { ...process.env };
delete env.WAYLAND_DISPLAY; delete env.DISPLAY;
// (In a process group of its own: stopping it stops everything it started.
// Headless, Chrome has no pointer at all, (hover: none) and (pointer: none),
// and its DevTools can't say otherwise: given a mouse here, a desktop is
// read as a desktop with one is, while a phone's touch, set per tab, says
// (hover: none) and (pointer: coarse) as a phone does.)
const chrome = spawn(CHROME, ["--headless=new", "--remote-debugging-port=0", `--user-data-dir=${profile}`, "--no-first-run", "--no-default-browser-check",
  "--hide-scrollbars", "--force-color-profile=srgb", "--disable-extensions", "--mute-audio",
  "--blink-settings=primaryPointerType=4,primaryHoverType=2,availablePointerTypes=4,availableHoverTypes=2", "about:blank"], { env, stdio: ["ignore", "ignore", "pipe"], detached: true });
chrome.stderr.resume();
chrome.on("error", (e) => { console.error(`can't start Chrome (${CHROME}): ${e.message}`); quit(2); });
let quitting = false;
// Chrome and everything it started stopped (its process group), and only
// once none of it is left, its profile removed: never under a renderer
// still writing to it. Five seconds, then the profile is left and said.
function quit(code) {
  if (quitting) return;
  quitting = true;
  server.close();
  const group = () => { if (!chrome.pid) return false; try { process.kill(-chrome.pid, 0); return true; } catch { return false; } };
  if (chrome.pid) { try { process.kill(-chrome.pid, "SIGKILL"); } catch {} }
  const t0 = Date.now();
  (function gone() {
    if (!group()) { try { fs.rmSync(profile, { recursive: true, force: true }); } catch {} process.exit(code); }
    if (Date.now() - t0 > 5000) { console.error(`Chrome didn't stop: its profile is left at ${profile}`); process.exit(code || 1); }
    setTimeout(gone, 50);
  })();
}
for (const sig of ["SIGINT", "SIGTERM", "SIGHUP"]) process.on(sig, () => quit(130));
process.on("uncaughtException", (e) => { console.error(e.stack || e); quit(1); });
process.on("unhandledRejection", (e) => { console.error((e && e.stack) || e); quit(1); });
setTimeout(() => { console.error("gave up after 20 minutes"); quit(124); }, 1200000).unref();
chrome.on("exit", (c) => { if (!quitting) { console.error("chrome exited: " + c); quit(1); } });
// Its port, when it writes it (looked for every 100 ms, the event loop free between).
let port = "";
for (const t0 = Date.now(); !port; await sleep(100)) {
  if (Date.now() - t0 > 15000) { console.error("chrome did not start"); quit(1); await new Promise(() => {}); }
  try { port = fs.readFileSync(path.join(profile, "DevToolsActivePort"), "utf8").split("\n")[0].trim(); } catch {}
}
const ws = new WebSocket((await (await fetch(`http://127.0.0.1:${port}/json/version`)).json()).webSocketDebuggerUrl);
await new Promise((ok, no) => {
  ws.addEventListener("open", ok, { once: true });
  ws.addEventListener("error", () => no(new Error("Chrome's DevTools connection failed as it opened")), { once: true });
  ws.addEventListener("close", () => no(new Error("Chrome's DevTools connection closed as it opened")), { once: true });
}).catch((e) => { console.error(e.message); quit(1); return new Promise(() => {}); });
let id = 0;
const pending = new Map(), listeners = [];
ws.addEventListener("message", (e) => {
  const m = JSON.parse(e.data);
  if (m.id && pending.has(m.id)) { const p = pending.get(m.id); pending.delete(m.id); m.error ? p.no(new Error(JSON.stringify(m.error))) : p.ok(m.result); }
  else listeners.slice().forEach((f) => f(m));
});
// A lost connection answers every command still waiting, and every command
// has its own deadline, so no tab waits for ever (nor the results with it).
const drop = (why) => { for (const [i, p] of pending) { pending.delete(i); p.no(new Error(why)); } };
ws.addEventListener("close", () => drop("Chrome's DevTools connection closed"));
ws.addEventListener("error", () => drop("Chrome's DevTools connection failed"));
const send = (method, params = {}, sessionId, within = 30000) => new Promise((ok, no) => {
  if (ws.readyState !== WebSocket.OPEN) return no(new Error(`${method}: Chrome's DevTools connection isn't open`));
  const i = ++id, t = setTimeout(() => { if (pending.delete(i)) no(new Error(`${method}: no answer in ${within / 1000} s`)); }, within);
  pending.set(i, { ok: (v) => { clearTimeout(t); ok(v); }, no: (e) => { clearTimeout(t); no(e); } });
  ws.send(JSON.stringify({ id: i, method, params, sessionId }));
});

// ---------------------------------------------------------------- one size, one look
async function job(size, theme) {
  const label = `[${sizeName(size)}@${size.dpr} ${theme}]`, out = [];
  const { targetId } = await send("Target.createTarget", { url: "about:blank" });
  const { sessionId } = await send("Target.attachToTarget", { targetId, flatten: true });
  const S = (m, p) => send(m, p, sessionId);
  // What came (its status, by address), what failed, and what the page said was wrong.
  const got = new Map(), asked = new Map(), lost = new Set(), errors = [];
  const hear = (m) => {
    if (m.sessionId !== sessionId) return;
    const p = m.params;
    if (m.method === "Network.requestWillBeSent") asked.set(p.requestId, p.request.url);
    if (m.method === "Network.responseReceived") { got.set(p.response.url, p.response.status); if (p.response.status >= 400) errors.push(`${p.response.status} for ${p.response.url.replace(BASE, "")}`); }
    if (m.method === "Network.loadingFailed" && !p.canceled) { lost.add(asked.get(p.requestId)); errors.push(`${p.errorText} for ${(asked.get(p.requestId) || "?").replace(BASE, "")}`); }
    if (m.method === "Runtime.exceptionThrown") errors.push(`exception: ${p.exceptionDetails.exception?.description || p.exceptionDetails.text}`);
    if (m.method === "Runtime.consoleAPICalled" && p.type === "error") errors.push(`console.error: ${p.args.map((a) => a.value ?? a.description).join(" ")}`);
    if (m.method === "Log.entryAdded" && p.entry.level === "error") errors.push(`${p.entry.text} ${p.entry.url || ""}`.trim());
  };
  listeners.push(hear);
  try {
    await S("Runtime.enable"); await S("Log.enable"); await S("Network.enable"); await S("Page.enable");
    await S("Network.setCacheDisabled", { cacheDisabled: true });
    // (Each tab as if in front: a page shown, its frames running, as on a phone.)
    await S("Emulation.setFocusEmulationEnabled", { enabled: true });
    await S("Emulation.setDeviceMetricsOverride", { width: size.w, height: size.h, deviceScaleFactor: size.dpr, mobile: size.mobile, screenWidth: size.w, screenHeight: size.h });
    if (size.mobile) await S("Emulation.setTouchEmulationEnabled", { enabled: true, maxTouchPoints: 5 });
    await S("Emulation.setEmulatedMedia", { features: [{ name: "prefers-reduced-motion", value: "reduce" }] });
    const ev = async (expr) => {
      const r = await S("Runtime.evaluate", { expression: expr, awaitPromise: true, returnByValue: true, userGesture: true });
      if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description || r.exceptionDetails.text);
      return r.result.value;
    };
    const until = async (expr, timeout = 5000) => { for (const t0 = Date.now(); Date.now() - t0 < timeout; await sleep(25)) if (await ev(`!!(${expr})`)) return true; return false; };
    // To a page and its load (20 s at most), what was heard of the last page
    // forgotten, so a picture that came there doesn't count here.
    const nav = async (url) => {
      got.clear(); asked.clear(); lost.clear();
      let f, t;
      const loaded = new Promise((ok, no) => {
        f = (m) => { if (m.sessionId === sessionId && m.method === "Page.loadEventFired") ok(); };
        t = setTimeout(() => no(new Error(`${url || "the page"}: no load in 20 s`)), 20000);
        listeners.push(f);
      });
      loaded.catch(() => {});
      try {
        const r = await S("Page.navigate", { url: BASE + url });
        if (r.errorText) throw new Error(`${url || "the page"}: ${r.errorText}`);
        await loaded;
      } finally { clearTimeout(t); listeners.splice(listeners.indexOf(f), 1); }
      await ev("document.fonts.ready.then(() => 1)");
    };
    // Down the page a screen at a time, so lazy pictures come, then back to its top.
    const through = async () => {
      const H = await ev("document.documentElement.scrollHeight");
      for (let y = 0; y < H; y += Math.round(size.h * 0.8)) { await ev(`scrollTo({ top: ${y}, behavior: 'instant' })`); await sleep(90); }
      await ev("scrollTo({ top: 0, behavior: 'instant' })");
      await until(PICTURES_IN, 8000);
      await sleep(150);
    };
    // A finger's tap on a phone (a touch down and up, of which the browser
    // makes the click, as a phone's does), the mouse's click on a desktop:
    // in the middle of the thing, brought to the middle of the screen first.
    // (Chrome's synthesizeTapGesture makes no click in its headless shell.)
    const tapAt = async (x, y) => {
      if (size.mobile) {
        await S("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [{ x, y }] });
        await sleep(30);
        await S("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
      } else for (const type of ["mouseMoved", "mousePressed", "mouseReleased"]) await S("Input.dispatchMouseEvent", { type, x, y, button: "left", clickCount: 1 });
      await sleep(80);
    };
    const tap = async (sel, i = 0) => {
      const xy = await ev(`(() => { const e = document.querySelectorAll(${JSON.stringify(sel)})[${i}]; if (!e) return null; e.scrollIntoView({ block: 'center', behavior: 'instant' }); const r = e.getBoundingClientRect(); return [r.left + r.width / 2, r.top + r.height / 2]; })()`);
      if (!xy) throw new Error(`nothing to tap: ${sel} [${i}]`);
      await sleep(40);
      await tapAt(xy[0], xy[1]);
    };
    // The page measured; its background pictures each come (one of an
    // image-set()'s addresses, with a 200), and every address of them a
    // picture that decodes.
    const decoded = new Map();
    const audit = async (what) => {
      const a = await ev(`${AUDIT}(${size.w})`);
      const problems = a.out.map((p) => `${what}: ${p}`);
      for (const b of a.bgs) {
        let ok = false;
        // (One of its addresses answered with a failure, or lost: no other comes.)
        const failed = () => b.urls.some((u) => (got.has(u) && got.get(u) !== 200) || lost.has(u));
        for (const t0 = Date.now(); !ok && !failed() && Date.now() - t0 < 4000; await sleep(50)) ok = b.urls.some((u) => got.get(u) === 200);
        ok = ok || b.urls.some((u) => got.get(u) === 200);
        if (!ok) problems.push(`${what}: background picture not there: ${b.urls.map((u) => u.replace(BASE, "")).join(" or ")} on ${b.at}`);
        for (const u of b.urls) {
          if (!decoded.has(u)) decoded.set(u, await ev(`(i => { i.src = ${JSON.stringify(u)}; return i.decode().then(() => i.naturalWidth > 0, () => false); })(new Image())`));
          if (!decoded.get(u)) problems.push(`${what}: background picture doesn't decode: ${u.replace(BASE, "")} on ${b.at}`);
        }
      }
      return problems;
    };
    const reach = (list) => ev(`${REACH}(${JSON.stringify(list)})`);
    // Every :has() rule taken out of the page's stylesheets, as an engine
    // without it reads them (an older Safari).
    const noHas = () => ev(`(() => { let n = 0; const strip = (rules, owner) => { for (let k = rules.length - 1; k >= 0; k--) { const r = rules[k]; if (r.selectorText === undefined && r.cssRules) strip(r.cssRules, r); else if (r.selectorText && r.selectorText.includes(':has(')) { owner.deleteRule(k); n++; } } };
      for (const s of document.styleSheets) { try { strip(s.cssRules, s); } catch (e) {} } return n; })()`);
    // The guide's Figure 5-2 (under ROOT: the dialog, or the guide's own
    // page) with :has() taken out: Classic's picture and its mark, then
    // Aqua's, chosen by a tap on its row; one picture and one mark each.
    const lookFigure = async (ROOT) => {
      const out = [], seen = () => ev(`[...document.querySelectorAll('${ROOT} .look-fig a[data-look]')].filter((a) => a.getClientRects().length).map((a) => (a.classList.contains('fig-zoom') ? 'mark ' : 'picture ') + a.dataset.look).sort().join(', ')`);
      await noHas();
      if (await ev("[...document.styleSheets].some((s) => { try { return [...s.cssRules].some(function f(r) { return (r.selectorText || '').includes(':has(') || (r.cssRules && [...r.cssRules].some(f)); }); } catch (e) { return false; } })")) out.push(":has() rules left in the stylesheets");
      for (const look of ["classic", "aqua"]) {
        if (look !== "classic") await tap(`${ROOT} .looks-m input[value="${look}"]`);
        const s = await seen();
        if (s !== `mark ${look}, picture ${look}`) out.push(`Figure 5-2 without :has(), ${look} chosen, shows ${s || "nothing"}`);
      }
      await tap(`${ROOT} .looks-m input[value="classic"]`);
      return out;
    };
    const dark = theme !== "light";
    const run = async (name, fn) => { const p = []; try { await fn(p); } catch (e) { p.push(`${e.message}`); } out.push([name, p]); };

    await nav(`?theme=${theme}`);
    await through();
    // A touch screen's pointer coarse and not hovering, a desktop's a mouse
    // (headless Chrome has none: it is started with one); and the words that
    // say how to point: Apps' status line and Two Readers' note.
    await run("its pointer as its screen's: touch on a phone or a tablet, a mouse on a desktop, and the page's words for it", async (p) => {
      const m = await ev("({ coarse: matchMedia('(pointer: coarse)').matches, hover: matchMedia('(hover: hover)').matches })");
      if (m.coarse !== size.mobile) p.push(`(pointer: coarse) is ${m.coarse} on a ${size.mobile ? "touch screen" : "desktop"}`);
      if (m.hover !== !size.mobile) p.push(`(hover: hover) is ${m.hover} on a ${size.mobile ? "touch screen" : "desktop"}`);
      const said = await ev("['#ts-about', '.xray-note'].map((s) => [...document.querySelectorAll(s + ' > .hover-only, ' + s + ' > .touch-only')].filter((e) => e.getClientRects().length).map((e) => e.textContent.trim()))");
      const want = size.mobile ? [/^Tap an app to read what it does\.$/, /^Tap “What It Reads”/] : [/^Point at an app to read what it does/, /^Point at a line of the tree/];
      ["Apps' status line", "Two Readers' note"].forEach((where, i) => { if (said[i].length !== 1 || !want[i].test(said[i][0])) p.push(`${where} says ${JSON.stringify(said[i])}, not ${want[i]}`); });
    });
    await run("the page: laid out at the screen's width, nothing off it or out of its window, every picture there", async (p) => {
      p.push(...await audit("the page"));
      // Dunes and "Olo" in the page's mode (their addresses are written out per mode).
      const art = await ev(`[getComputedStyle(document.querySelector('.hero-wall')).backgroundImage, getComputedStyle(document.querySelector('.hero-logo .logo-olo')).backgroundImage]`);
      if (/wall-dunes-dark/.test(art[0]) !== dark || !/wall-dunes/.test(art[0])) p.push(`the hero's Dunes not in ${theme}'s mode: ${art[0].replaceAll(BASE, "")}`);
      if (/olo-on-dark\.svg/.test(art[1]) !== dark || !/olo(-on-dark)?\.svg/.test(art[1])) p.push(`"Olo" not in ${theme}'s ink: ${art[1].replaceAll(BASE, "")}`);
      // The hero can't be scrolled inside itself (Dunes' box runs past its
      // foot): not by a script, nor by bringing its guide button to the
      // middle of the screen, as find in page does; its logo stays put.
      const h = await ev(`(() => { const h = document.querySelector('.hero'), logo = () => document.querySelector('.hero-logo').getBoundingClientRect().top - h.getBoundingClientRect().top, at = logo();
        h.scrollTop = 200; h.scrollLeft = 40; document.querySelector('.hero-actions .button.guide').scrollIntoView({ block: 'center', behavior: 'instant' });
        const r = [h.scrollTop, h.scrollLeft, at, logo()]; scrollTo({ top: 0, behavior: 'instant' }); return r; })()`);
      if (h[0] || h[1] || Math.abs(h[2] - h[3]) > 0.5) p.push(`the hero scrolls inside itself: scrolled ${h[1]},${h[0]}, its logo from ${Math.round(h[2])} to ${Math.round(h[3])} points down it`);
    });
    // Deskbar as it is by itself (open at the top of a page 1240 points wide
    // or more, folded at the top of anything narrower and, everywhere, past
    // the line it folds at), then opened and folded by its button, its state
    // said each time (its class and aria-expanded); open, on the screen and
    // never taller than it, each row in a finger's reach on a touch screen,
    // and its foot (the User's Guide) brought up by its own scroll, there and
    // opening the guide. Left folding by itself, as it was found.
    await run("Deskbar folded and open, at the top and past it: by itself as it should be and by its button, on the screen, its last link in reach", async (p) => {
      const isFolded = "document.querySelector('#deskbar').classList.contains('is-folded')";
      const state = (f) => `${isFolded} === ${f} && document.querySelector('.db-fold').getAttribute('aria-expanded') === '${!f}'`;
      for (const [at, y, auto] of [["at the top", "0", size.w < 1240], ["past the top", "document.documentElement.scrollHeight * 0.4", true]]) {
        await ev(`document.querySelector('#deskbar').dataset.folded = 'auto'; scrollTo({ top: ${y}, behavior: 'instant' })`);
        if (!(await until(state(auto), 2000))) p.push(`Deskbar ${auto ? "open" : "folded"} ${at}, where by itself it is ${auto ? "folded" : "open"}`);
        if (await ev(isFolded)) {
          p.push(...await audit(`Deskbar folded, ${at}`));
          await tap(".db-fold");
          if (!(await until(state(false), 2000))) { p.push(`Deskbar didn't open from its fold button, ${at}`); continue; }
        }
        p.push(...await audit(`Deskbar open, ${at}`));
        const bar = await ev("(r => [r.top, r.bottom])(document.querySelector('#deskbar').getBoundingClientRect())");
        if (bar[0] < -0.5 || bar[1] > size.h + 0.5) p.push(`Deskbar open, ${at}: at ${Math.round(bar[0])}..${Math.round(bar[1])}, taller than the screen (${size.h})`);
        if (size.mobile) p.push(...(await reach([["#deskbar .db-apps a", 21, 1], ["#deskbar .db-agent", 21, 1], ["#deskbar .db-tray button", 21, 1], ["#deskbar .db-guide", 21, 1], ["#deskbar .db-fold", 21, 1]])).map((x) => `Deskbar open, ${at}: ${x}`));
        if (y !== "0") {
          const g = await ev("(() => { const b = document.querySelector('#deskbar .db-body'); b.scrollTop = b.scrollHeight; const r = document.querySelector('#deskbar .db-guide').getBoundingClientRect(); return [r.top, r.bottom]; })()");
          if (g[0] < -0.5 || g[1] > size.h + 0.5) p.push(`Deskbar open, ${at}: its User's Guide at ${Math.round(g[0])}..${Math.round(g[1])}, off the screen (${size.h}) even scrolled to it`);
          else {
            await tap("#deskbar .db-guide");
            if (!(await until(OPENED, 10000))) p.push(`Deskbar open, ${at}: its User's Guide didn't open the guide`);
            await ev("document.querySelector('#manual').open && document.querySelector('#manual [data-close]').click()");
            if (!(await until("!document.querySelector('#manual').open && !location.hash", 3000))) p.push("the guide opened from Deskbar didn't close back to the page");
          }
        }
        // (On a phone, at the top, folded by a tap on the dimmed page under it, as its links fold it; past the top, by its button.)
        if (size.w <= 599 && y === "0" && !(await ev(isFolded))) {
          // (Where Deskbar leaves any of the page to be seen: on a phone on its side it takes the whole screen.)
          const pt = await ev("(() => { const s = document.querySelector('.db-scrim'), b = document.querySelector('#deskbar').getBoundingClientRect(); if (getComputedStyle(s).display === 'none') return 'none'; const y = Math.round(Math.min(innerHeight - 8, (b.bottom + innerHeight) / 2)), hit = document.elementFromPoint(innerWidth / 2, y); return hit === s ? [innerWidth / 2, y] : null; })()");
          if (pt === "none") p.push("Deskbar open on a phone, with no dimmed page under it");
          else if (pt) { await tapAt(pt[0], pt[1]); if (!(await until(state(true), 2000))) p.push("Deskbar open on a phone didn't fold at a tap on the dimmed page under it"); }
        }
        if (!(await ev(isFolded))) { await tap(".db-fold"); if (!(await until(state(true), 2000))) p.push(`Deskbar didn't fold from its fold button, ${at}`); }
      }
      await ev("document.querySelector('#deskbar').dataset.folded = 'auto'; scrollTo({ top: 0, behavior: 'instant' })");
      if (!(await until(state(size.w < 1240), 2000))) p.push("Deskbar not back to itself at the top");
    });
    // Every window's every menu, opened by a tap on its title: on the screen;
    // over its neighbors (a tap on its first command under a later title,
    // whose reach hangs into it on a touch screen, is the command's); its
    // commands in a finger's reach on a touch screen; and fitted on the
    // screen again when the screen turns (or the window narrows) with it open.
    await run("every window's every menu: on the screen, over its neighbors, its commands in reach, fitted again when the screen turns", async (p) => {
      const n = await ev("document.querySelectorAll('.sec .menu-title').length");
      for (let i = 0; i < n; i++) {
        await tap(".sec .menu-title", i);
        const what = await ev(`(t => t.closest('.sec').id + "'s " + t.textContent + ' menu')(document.querySelectorAll('.sec .menu-title')[${i}])`);
        if (!(await ev("!!document.querySelector('.sec .menu.open .menu-list:not([hidden])')"))) { p.push(`${what} didn't open`); continue; }
        // (Measured as it opens, before anything brings a command into sight: its top and foot on the screen, its top and foot its own, not Deskbar's.)
        for (const x of await ev(`(() => { const l = document.querySelector('.sec .menu.open .menu-list'), r = l.getBoundingClientRect(), out = [];
          if (r.top < -0.5 || r.bottom > innerHeight + 0.5) out.push('at ' + Math.round(r.top) + '..' + Math.round(r.bottom) + ', past the screen (' + innerHeight + ')');
          for (const y of [r.top + 2, r.bottom - 2]) { const hit = document.elementFromPoint(r.left + r.width / 2, Math.min(Math.max(y, 1), innerHeight - 1)); if (!hit || !l.contains(hit)) out.push('its ' + (y < r.top + 10 ? 'top' : 'foot') + ' under ' + (hit ? (hit.closest('#deskbar') ? 'Deskbar' : hit.tagName.toLowerCase()) : 'nothing')); }
          return out; })()`)) p.push(`${what}: ${x}`);
        p.push(...await audit(what));
        for (const x of await ev(`(() => { const m = document.querySelector('.sec .menu.open'), l = m.querySelector('.menu-list'), first = l.querySelector('button'), fr = first.getBoundingClientRect(), out = [];
          for (let s = m.nextElementSibling; s; s = s.nextElementSibling) {
            const t = s.querySelector('.menu-title'), tr = t.getBoundingClientRect(), x0 = Math.max(tr.left, fr.left), x1 = Math.min(tr.right, fr.right);
            if (x1 - x0 < 2) continue;
            for (const y of [fr.top + 3, fr.top + fr.height / 2]) { const hit = document.elementFromPoint((x0 + x1) / 2, y); if (!hit || !l.contains(hit)) out.push('a tap on “' + first.textContent.trim() + '” under ' + t.textContent + ' lands on ' + (!hit ? 'nothing' : hit.closest('.menu-title') ? 'the ' + hit.closest('.menu-title').textContent + ' title' : hit.tagName.toLowerCase())); }
          }
          return out; })()`)) p.push(`${what}: ${x}`);
        if (size.mobile) p.push(...(await reach([[".sec .menu.open .menu-list button", 21, 1]])).map((x) => `${what}: ${x}`));
        await ev("document.body.click()");
      }
      // From View, open, to Go: on a touch screen a tap on Go opens it and it
      // stays open (a finger's tap makes a pointerenter before its click,
      // which would close it again); with a mouse, moving onto Go opens it,
      // as on a menu bar.
      await tap("#two-readers .menu-title", 1);
      if (size.mobile) await tap("#two-readers .menu-title", 2);
      else {
        const xy = await ev("(r => [r.left + r.width / 2, r.top + r.height / 2])(document.querySelectorAll('#two-readers .menu-title')[2].getBoundingClientRect())");
        await S("Input.dispatchMouseEvent", { type: "mouseMoved", x: xy[0], y: xy[1] }); await sleep(80);
      }
      const go = await ev("[...document.querySelectorAll('#two-readers .menu')].map((m) => m.querySelector('.menu-title').getAttribute('aria-expanded') + '/' + !m.querySelector('.menu-list').hidden)");
      if (go[2] !== "true/true" || go[1] !== "false/false") p.push(`${size.mobile ? "a tap on" : "the mouse moved onto"} two-readers's Go with its View menu open leaves View ${go[1]}, Go ${go[2]} (open/shown), not Go open`);
      await ev("document.body.click()");
      // Two Readers' last menu, open while the screen turns (on a desktop,
      // while the window narrows to 900 points), and back: on the screen both ways.
      const turn = size.mobile ? [size.h, size.w] : [900, size.h];
      await tap("#two-readers .menu-title", 2);
      for (const [w, h] of [turn, [size.w, size.h]]) {
        await S("Emulation.setDeviceMetricsOverride", { width: w, height: h, deviceScaleFactor: size.dpr, mobile: size.mobile, screenWidth: w, screenHeight: h });
        await sleep(400);
        // (Across, always on the screen; up and down too while its title is: the page laid out again may have moved it out of sight.)
        const r = await ev("(l => l && !l.hidden ? (r => (t => [r.left, r.right, r.top, r.bottom, t.top >= 0 && t.bottom <= innerHeight])(l.parentNode.firstChild.getBoundingClientRect()))(l.getBoundingClientRect()) : null)(document.querySelector('#two-readers .menu.open .menu-list'))");
        if (!r) p.push(`two-readers's Go menu closed when the screen turned to ${w} x ${h}`);
        else if (r[0] < -0.5 || r[1] > w + 0.5 || (r[4] && (r[2] < -0.5 || r[3] > h + 0.5))) p.push(`two-readers's Go menu off the screen turned to ${w} x ${h}: at ${Math.round(r[0])}..${Math.round(r[1])} x ${Math.round(r[2])}..${Math.round(r[3])}`);
      }
      await ev("document.body.click()");
    });
    await run("every look chosen: its picture there in the page's mode, the list in its window", async (p) => {
      for (const v of await ev("[...document.querySelectorAll('input[name=look]')].map(i => i.value)")) {
        await tap(`input[name=look][value="${v}"]`);
        const pic = `[...document.querySelectorAll('.looks-pic img')].filter(i => i.getClientRects().length)`;
        await until(`${pic}.length === 1 && ${pic}[0].complete`, 6000);
        const s = await ev(`(s => ({ checked: document.querySelector('input[name=look][value="${v}"]').checked, n: s.length, look: s[0] && s[0].dataset.look, dark: s[0] && s[0].classList.contains('only-dark'), ok: s[0] && s[0].complete && s[0].naturalWidth > 0, w: s[0] && s[0].getBoundingClientRect().width, h: s[0] && s[0].getBoundingClientRect().height }))(${pic})`);
        if (!s.checked) p.push(`the ${v} look wasn't chosen by a tap on it`);
        else if (s.n !== 1 || s.look !== v || s.dark !== dark || !s.ok || !(s.w > 0 && s.h > 0)) p.push(`the ${v} look's picture: ${JSON.stringify(s)}`);
        const said = await ev("document.querySelector('.looks').dataset.look");
        if (said !== v) p.push(`the ${v} look: its window says ${said} (data-look, for an engine without :has())`);
        p.push(...await audit(`the ${v} look`));
      }
      // Tokyo Night under its own line across the list, one look to a row;
      // two to a row, beside Aqua with a line between them, the six in
      // three even rows, the line across gone.
      const sep = await ev(`(s => { const l = s.parentElement, two = getComputedStyle(l).gridTemplateColumns.split(' ').length === 2, r = s.getBoundingClientRect();
        const lab = (v) => l.querySelector('input[value="' + v + '"]').closest('label'), tn = lab('tokyo-night').getBoundingClientRect(), aq = lab('aqua').getBoundingClientRect(), rule = getComputedStyle(lab('tokyo-night'), '::before');
        if (!two) return getComputedStyle(s).display !== 'none' && r.width >= l.clientWidth - 6 - 12 - 1 || ['one to a row', getComputedStyle(s).display, Math.round(r.width), l.clientWidth];
        return getComputedStyle(s).display === 'none' && Math.abs(tn.top - aq.top) < 1 && tn.left > aq.right && rule.borderLeftStyle === 'solid' && Math.abs(parseFloat(rule.left) + 12) < 0.5 || ['two to a row', getComputedStyle(s).display, Math.round(tn.top - aq.top), Math.round(tn.left - aq.right), rule.borderLeftStyle, rule.left]; })(document.querySelector('.looks-sep'))`);
      if (sep !== true) p.push(`Tokyo Night not set as it should be in the list: ${JSON.stringify(sep)}`);
      await tap('input[name=look][value="classic"]');
    });
    await run("every icon set chosen: its sixteen icons there", async (p) => {
      for (const v of await ev("[...document.querySelectorAll('input[name=iconset]')].map(i => i.value)")) {
        await tap(`input[name=iconset][value="${v}"]`);
        const bg = "getComputedStyle(document.querySelector('.iconset-icons i')).backgroundImage";
        if (!(await until(`${bg}.includes('iconset-${v}-')`, 3000))) { p.push(`the ${v} icon set's strip isn't drawn: ${(await ev(bg)).replaceAll(BASE, "")}`); continue; }
        const icons = await ev("[...document.querySelectorAll('.iconset-icons i')].map(i => { const r = i.getBoundingClientRect(); return r.width === 64 && r.height === 64 && getComputedStyle(i).backgroundImage === getComputedStyle(document.querySelector('.iconset-icons i')).backgroundImage; })");
        if (icons.length !== 16 || !icons.every(Boolean)) p.push(`the ${v} icon set: ${icons.filter(Boolean).length} of ${icons.length} icons drawn 64 x 64 from its strip`);
        // Each its own icon: the strip at 1024 x 64, each icon 64 points further along it; and the set chosen on its window too.
        for (const x of await ev(`(() => { const bad = [], said = document.querySelector('#iconset').dataset.set; if (said !== '${v}') bad.push('its window says ' + said + ' (data-set, for an engine without :has())');
          [...document.querySelectorAll('.iconset-icons i')].forEach((i, n) => { const cs = getComputedStyle(i), name = i.parentElement.textContent.trim();
            const label = i.nextElementSibling;
            if (label.scrollWidth > label.clientWidth) bad.push(name + ' is cut off under its icon');
            if (cs.backgroundSize !== '1024px 64px') bad.push(name + ' from a strip ' + cs.backgroundSize);
            if (parseFloat(cs.backgroundPositionX) !== -64 * n) bad.push(name + ' at ' + cs.backgroundPositionX + ' along its strip, not ' + (-64 * n) + 'px');
            if (parseFloat(cs.backgroundPositionY) !== 0) bad.push(name + ' ' + cs.backgroundPositionY + ' down its strip, not at its top'); });
          return bad; })()`)) p.push(`the ${v} icon set: ${x}`);
        // (An icon view's icons each clear of the next: none drawn over another.)
        for (const o of await ev("(r => r.flatMap((a, i) => r.slice(i + 1).filter(b => a.left < b.right - 0.5 && b.left < a.right - 0.5 && a.top < b.bottom - 0.5 && b.top < a.bottom - 0.5).map(b => a.n + ' and ' + b.n)))([...document.querySelectorAll('.iconset-icons li')].map(li => { const r = li.querySelector('i').getBoundingClientRect(); return { n: li.textContent.trim(), left: r.left, right: r.right, top: r.top, bottom: r.bottom }; }))")) p.push(`the ${v} icon set: ${o} drawn over each other`);
        p.push(...await audit(`the ${v} icon set`));
      }
    });
    await run("Two Readers' tree, the plate's notes and Install's source, each on the screen", async (p) => {
      await tap("[data-xray=agent]");
      if (!(await ev("document.querySelector('#xray').dataset.mode === 'agent'"))) p.push("“What It Reads” didn't show the tree's boxes");
      p.push(...await audit("Two Readers, What It Reads"));
      await tap("[data-xray=person]");
      // Each of the plate's numbers tapped on its middle: the balloon says its
      // own note's words (never a neighbor's), and goes at a second tap.
      const notes = await ev("document.querySelectorAll('.note').length");
      for (let i = 0; i < notes; i++) {
        const [num, want] = await ev(`(n => [n.textContent.trim(), document.querySelector(n.getAttribute('href')).textContent.trim()])(document.querySelectorAll('.note')[${i}])`);
        await tap(".note b", i);
        const said = await ev("(b => b.hidden ? null : b.textContent.trim())(document.querySelector('#plate-balloon'))");
        if (said !== want) p.push(`a tap on the plate's ${num} opened ${said === null ? "no balloon" : "“" + said.slice(0, 32) + "…”"}, not its own note`);
        p.push(...await audit(`the plate's note ${num}`));
        await tap(".note b", i);
        if (!(await ev("document.querySelector('#plate-balloon').hidden"))) p.push(`the plate's ${num}: a second tap didn't put its balloon away`);
      }
      // Install's Copy, there to be seen, and what a tap on it copies: the
      // commands as they are run, the line that goes on the one before kept
      // with its backslash and indent, no prompts.
      const copy = await ev("(c => c && c.getClientRects().length ? (r => [r.left, r.right])(c.getBoundingClientRect()) : null)(document.querySelector('.install-cmd .copy'))");
      if (!copy) p.push("Install's Copy isn't there to be seen");
      else {
        if (copy[0] < -0.5 || copy[1] > size.w + 0.5) p.push(`Install's Copy off the screen: ${Math.round(copy[0])}..${Math.round(copy[1])}`);
        await ev("Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: (t) => { window.__copied = t; return Promise.resolve(); } } })");
        await tap(".install-cmd .copy");
        const c = await ev("[window.__copied, document.querySelector('.install-cmd .copy').textContent]");
        const want = "curl -fLO \\\n    https://github.com/benmyles/olo/releases/latest/download/olo-installer-x86_64 &&\n    chmod +x olo-installer-x86_64 && ./olo-installer-x86_64";
        if (c[0] !== want) p.push(`Install's Copy copied ${JSON.stringify(c[0])}, not the commands whole`);
        if (c[1] !== "Copied") p.push(`Install's Copy said “${c[1]}” after a tap, not “Copied”`);
      }
      const headings = ".install-steps details.more > summary";
      const options = await ev(`[...document.querySelectorAll('${headings}')].map(h => h.textContent)`);
      if (!options.length) p.push("No install options to open");
      for (const [i, option] of options.entries()) {
        await tap(headings, i);
        if (!await ev(`document.querySelectorAll('${headings}')[${i}].parentElement.open`)) p.push(`A tap didn't open “${option}”`);
      }
      p.push(...await audit("Install options"));
      // A listing can scroll inside a frame that fits the page.
      const clipped = await ev(`[...document.querySelectorAll('.code, .install-cmd .term-body')]
        .filter(e => e.scrollWidth > e.clientWidth)
        .map(e => e.innerText.split('\\n')[0] + ' needs ' + e.scrollWidth + ' points in ' + e.clientWidth)`);
      p.push(...clipped);
      await ev("document.querySelectorAll('.install-steps details.more').forEach(e => { e.open = false; })");
    });
    if (size.mobile) await run("every control within a finger's reach (44 points, or its look's own size and a reach round it)", async (p) => {
      p.push(...await ev(`${REACH}(${JSON.stringify(FINGER)})`));
      await ev("scrollTo({ top: 0, behavior: 'instant' })"); await sleep(150);
    });
    await run("every app's Get Info on the screen, its picture there at its own size in the page's mode", async (p) => {
      const n = await ev("document.querySelectorAll('#app-icons button[data-app]').length");
      const mode = dark ? "dark" : "light";
      for (let i = 0; i < n; i++) {
        // What the button tapped says it opens: that app, its picture in the page's mode, at its size.
        const want = await ev(`(b => ({ slug: b.dataset.app, name: b.querySelector('span').textContent, w: +b.dataset.w, h: +b.dataset.h }))(document.querySelectorAll('#app-icons button[data-app]')[${i}])`);
        await tap("#app-icons button[data-app]", i);
        await until(`document.querySelector('#app-info').open && document.querySelector('#ai-name').textContent === ${JSON.stringify(want.name)} && (i => i.complete && i.naturalWidth > 0 && i.currentSrc.includes('/app-${want.slug}-${mode}-'))(document.querySelector('#ai-shot-img'))`, 6000);
        const s = await ev(`(() => { const d = document.querySelector('#app-info'), r = d.getBoundingClientRect(), img = document.querySelector('#ai-shot-img'), ir = img.getBoundingClientRect();
          return { app: document.querySelector('#ai-name').textContent, open: d.open, l: r.left, r: r.right, t: r.top, b: r.bottom, src: img.currentSrc.replace(location.origin + '/', ''), ok: img.complete && img.naturalWidth > 0, w: ir.width, h: ir.height, aw: +img.getAttribute('width'), ah: +img.getAttribute('height') }; })()`);
        if (!s.open) { p.push(`${want.name}: its Get Info didn't open`); continue; }
        if (s.app !== want.name) p.push(`a tap on ${want.name} opened ${s.app}'s Get Info`);
        if (s.l < -0.5 || s.r > size.w + 0.5 || s.t < -0.5 || s.b > size.h + 0.5) p.push(`${want.name}'s Get Info off the screen: ${Math.round(s.l)}..${Math.round(s.r)} x ${Math.round(s.t)}..${Math.round(s.b)}`);
        if (size.w <= 599 && Math.abs(s.t - 44) > 0.5) p.push(`${want.name}'s Get Info not flush under Deskbar's bar: its tab at ${Math.round(s.t)}, not 44`);
        if (!s.ok || !s.src.includes(`app-${want.slug}-${mode}-`) || !/-[12]x\.webp$/.test(s.src)) p.push(`${want.name}'s picture isn't its own in ${mode}: ${s.src}`);
        if (s.aw !== want.w || s.ah !== want.h || s.w !== want.w || s.h !== want.h) p.push(`${want.name}'s picture drawn ${s.w}x${s.h} (its <img> ${s.aw}x${s.ah}) where its button says ${want.w}x${want.h}`);
        if (size.mobile) p.push(...(await reach([["#app-info .ai-nav .button", 21, 1], ["#app-info .ai-close-box", 21, 1]])).map((x) => `${want.name}'s Get Info: ${x}`));
        p.push(...await audit(`${want.name}'s Get Info`));
        await ev("document.querySelector('#ai-close').click()");
        await until("!document.querySelector('#app-info').open", 2000);
      }
      // Rex's picture moved along and its words down, then Next, then
      // Previous: each app from its words' top and its picture's left edge.
      await tap("#app-icons button[data-app]", 0);
      await until("document.querySelector('#app-info').open", 3000);
      for (const [go, to] of [["#ai-next", "Next"], ["#ai-prev", "Previous"]]) {
        await ev("(() => { const s = document.querySelector('#ai-shot'), b = document.querySelector('#app-info .ai-body'); s.scrollLeft = 160; b.scrollTop = 120; })()");
        await tap(go);
        const at = await ev("[document.querySelector('#ai-shot').scrollLeft, document.querySelector('#app-info .ai-body').scrollTop, document.querySelector('#ai-name').textContent]");
        if (at[0] || at[1]) p.push(`${to} to ${at[2]}: its picture ${at[0]} points along and its words ${at[1]} down, where the app before was left`);
      }
      await ev("document.querySelector('#ai-close').click()");
      await until("!document.querySelector('#app-info').open", 2000);
    });
    // Agent view as a reader opens it, from Deskbar's switch (Deskbar opened
    // first where it is folded), and left by its Back to the Page, both
    // tapped: nothing over the view (Deskbar folded again where it lay over
    // the page, its dimming with it), and the page back as it was.
    await run("Agent view opened from Deskbar's switch and left by its Back, both tapped: on the screen, nothing over it", async (p) => {
      await ev("scrollTo({ top: 0, behavior: 'instant' })"); await sleep(100);
      if (await ev("document.querySelector('#deskbar').classList.contains('is-folded')")) { await tap(".db-fold"); await sleep(100); }
      await tap("#deskbar .db-agent");
      if (!(await until("document.documentElement.dataset.view === 'agent'", 3000))) { p.push("Agent view didn't open at a tap on Deskbar's switch"); return; }
      if (size.w < 1240 && !(await ev("document.querySelector('#deskbar').classList.contains('is-folded')"))) p.push("Deskbar still open over Agent view");
      const back = await ev("(b => { const r = b.getBoundingClientRect(), hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2); return !hit ? 'nothing' : b.contains(hit) ? '' : hit.tagName.toLowerCase() + '.' + String(hit.className).split(' ').join('.'); })(document.querySelector('#agent-back'))");
      if (back) p.push(`a tap on Agent view's Back to the Page lands on ${back}`);
      p.push(...await audit("Agent view"));
      await tap("#agent-back");
      if (!(await until("document.documentElement.dataset.view !== 'agent' && document.querySelector('#agent-view').hidden", 3000))) p.push("Agent view's Back to the Page didn't bring the page back");
      await ev("document.querySelector('#deskbar').dataset.folded = 'auto'; scrollTo({ top: 0, behavior: 'instant' })"); await sleep(100);
    });
    await run("the guide: every page on the screen, its pictures there, and a picture seen whole", async (p) => {
      await ev("scrollTo({ top: 0, behavior: 'instant' })"); await sleep(150);
      await tap(".hero-actions .button.guide");
      if (!(await until(OPENED, 10000))) { p.push("the guide didn't open"); return; }
      // Every page its book says it has (data-pages), each turned to and
      // measured; a page it won't turn to is a failure, not a page passed by.
      const pages = await ev("+document.querySelector('#manual .book').dataset.pages || 0"), met = new Set();
      if (!pages) p.push("the guide's book doesn't say how many pages it has (data-pages)");
      if (size.mobile) p.push(...(await reach([["#manual .mn-tray button", 21], ["#manual .mn-top .button", 21], ["#manual .mn-bot .button", 21]])).map((x) => `the guide's bars: ${x}`));
      let last = "";
      for (let n = 1; n <= pages; n++) {
        if (!(await ev(SHOWN)).includes(n)) {
          await ev(`location.hash = '#manual/p-${n}'`);
          if (!(await until(`${SHOWN}.includes(${n}) && !${TURNING}`, 4000))) { p.push(`the guide didn't turn to page ${n}`); continue; }
        }
        const shown = await ev(SHOWN);
        shown.forEach((k) => met.add(k));
        if (shown.join("–") === last) continue;
        last = shown.join("–");
        await until(PICTURES_IN, 6000);
        p.push(...await audit(`the guide's page${shown.length > 1 ? "s" : ""} ${last}`));
        p.push(...await ev(`[...document.querySelectorAll('#manual .book[data-fit="fixed"] .page:not([hidden])')].flatMap(page => {
          const foot = page.querySelector('.pg-folio'), end = page.querySelector('.pg-body').lastElementChild;
          if (!foot || !end) return [];
          const over = end.getBoundingClientRect().bottom - foot.getBoundingClientRect().top;
          return over > 0.5 ? ['Page ' + page.dataset.page + ' runs ' + Math.ceil(over) + ' points into its footer'] : [];
        })`));
      }
      const unmet = Array.from({ length: pages }, (_, k) => k + 1).filter((k) => !met.has(k));
      if (unmet.length) p.push(`the guide's pages never shown: ${unmet.join(", ")} of its ${pages}`);
      // A figure seen whole: the plate, its picture inside the screen.
      await ev("location.hash = '#manual/p-11'"); await until(`${SHOWN}.includes(11) && !${TURNING}`, 4000);
      await ev("(z => { z.scrollIntoView({ block: 'center', behavior: 'instant' }); z.click(); })([...document.querySelectorAll('#manual .page:not([hidden]) .fig-zoom')].find(z => z.getClientRects().length))");
      const img = "document.querySelector('#manual .mn-plate-view img')";
      if (!(await until(`!document.querySelector('#manual .mn-plate').hidden && ${img}.complete && ${img}.naturalWidth > 0`, 5000))) p.push("a picture seen whole didn't come");
      else {
        await sleep(150);
        const v = await ev(`(() => { const v = document.querySelector('#manual .mn-plate-view').getBoundingClientRect(); return [v.left, v.right, v.top, v.bottom]; })()`);
        if (v[0] < -0.5 || v[1] > size.w + 0.5 || v[2] < -0.5 || v[3] > size.h + 0.5) p.push(`a picture seen whole: its view off the screen (${v.map(Math.round).join(", ")})`);
        // Fitted: the picture whole inside its view's own room, at its own shape.
        const fit = await ev(`(() => { const v = document.querySelector('#manual .mn-plate-view'), i = v.querySelector('img'), vr = v.getBoundingClientRect(), ir = i.getBoundingClientRect(), l = vr.left + v.clientLeft, t = vr.top + v.clientTop;
          const inside = ir.left >= l - 0.5 && ir.top >= t - 0.5 && ir.right <= l + v.clientWidth + 0.5 && ir.bottom <= t + v.clientHeight + 0.5, shape = Math.abs(ir.width / ir.height - i.naturalWidth / i.naturalHeight) < 0.02;
          return inside && shape || { picture: [ir.left, ir.top, ir.right, ir.bottom].map(Math.round), room: [l, t, l + v.clientWidth, t + v.clientHeight].map(Math.round), shape }; })()`);
        if (fit !== true) p.push(`a picture seen whole isn't fitted inside its view: ${JSON.stringify(fit)}`);
        p.push(...await audit("a picture seen whole"));
      }
      await ev("document.querySelector('#manual [data-plate-close]').click()"); await sleep(100);
      await ev("document.querySelector('#manual [data-close]').click()");
      if (!(await until("!document.querySelector('#manual').open && !location.hash", 3000))) p.push("the guide didn't close back to the page (its address still #manual)");
    });
    // Without :has() (an older Safari): its rules taken out of the page's
    // stylesheets, every look and icon set chosen still draws its own, from
    // what site.js writes on their windows.
    // A look and an icon set kept from before, as a browser keeps them on a
    // reload or Back (the radios set, no change said, then pageshow): the
    // look's picture, the set's icons, its words and its name all said at
    // once; a set chosen apart from its look kept as chosen.
    await run("a look and icon set kept from before (a reload, Back): all said at once", async (p) => {
      const keep = (look, set) => ev(`(() => { document.querySelector('input[name=look][value="${look}"]').checked = true; document.querySelector('input[name=iconset][value="${set}"]').checked = true; dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true }));
        return { look: document.querySelector('.looks').dataset.look, set: document.querySelector('#iconset').dataset.set, about: document.querySelector('#iconset-about').textContent, label: document.querySelector('#iconset-icons').getAttribute('aria-label') }; })()`);
      for (const [look, set, name, words] of [["aqua", "flat", "Flat", /^Flat\. Flat, front-facing/], ["tokyo-night", "classic", "Classic", /^Classic\. Tokyo Night uses Classic's icons/]]) {
        const k = await keep(look, set);
        if (k.look !== look || k.set !== set || !words.test(k.about) || !k.label.includes(`in the ${name} set`)) p.push(`${look} and ${set} kept: ${JSON.stringify(k)}`);
      }
      await tap('input[name=look][value="classic"]');
    });
    await run("without :has() (an older Safari): every look and icon set chosen still drawn", async (p) => {
      const taken = await ev(`(() => { let n = 0; const strip = (rules, owner) => { for (let k = rules.length - 1; k >= 0; k--) { const r = rules[k]; if (r.selectorText === undefined && r.cssRules) strip(r.cssRules, r); else if (r.selectorText && r.selectorText.includes(':has(')) { owner.deleteRule(k); n++; } } };
        for (const s of document.styleSheets) { try { strip(s.cssRules, s); } catch (e) {} } return n; })()`);
      if (!taken) p.push("no :has() rule found to take out");
      const choose = (name, v) => ev(`(r => { r.checked = true; r.dispatchEvent(new Event('change', { bubbles: true })); })(document.querySelector('input[name=${name}][value="${v}"]'))`);
      const pic = `[...document.querySelectorAll('.looks-pic img')].filter(i => i.getClientRects().length)`;
      for (const v of await ev("[...document.querySelectorAll('input[name=look]')].map(i => i.value)")) {
        await choose("look", v);
        await until(`${pic}.length === 1 && ${pic}[0].complete`, 6000);
        const s = await ev(`(s => s.map(i => i.dataset.look + (i.classList.contains('only-dark') ? ' (dark)' : ' (light)')))(${pic})`);
        if (s.length !== 1 || s[0] !== `${v} (${dark ? "dark" : "light"})`) p.push(`the ${v} look shows ${s.length ? s.join(", ") : "no picture"}`);
      }
      for (const v of await ev("[...document.querySelectorAll('input[name=iconset]')].map(i => i.value)")) {
        await choose("iconset", v);
        const bg = await ev("getComputedStyle(document.querySelector('.iconset-icons i')).backgroundImage");
        if (!bg.includes(`iconset-${v}-`)) p.push(`the ${v} icon set draws ${bg.replaceAll(BASE, "")}`);
      }
    });
    await run("the guide's Figure 5-2 without :has() (an older Safari), on page 23", async (p) => {
      await ev("location.hash = '#manual/p-23'");
      if (!(await until(`${OPENED} && ${SHOWN}.includes(23) && !${TURNING}`, 10000))) { p.push("the guide didn't open on page 23"); return; }
      p.push(...(await lookFigure("#manual")).map((x) => `the guide on page 23: ${x}`));
      await ev("document.querySelector('#manual [data-close]').click()");
      if (!(await until("!document.querySelector('#manual').open && !location.hash", 3000))) p.push("the guide didn't close back to the page");
    });
    await run("the guide's own page: nothing off the screen, every picture there; Figure 5-2 without :has()", async (p) => {
      await nav(`assets/manual.html?theme=${theme}`);
      await through();
      p.push(...await audit("the guide's own page"));
      p.push(...(await lookFigure("")).map((x) => `the guide's own page: ${x}`));
    });
    out.push(["no error and no failed request", errors.map((e) => e.slice(0, 200))]);
  } catch (e) {
    out.push(["ran to its end", [e.message]]);
  } finally {
    listeners.splice(listeners.indexOf(hear), 1);
    await send("Target.closeTarget", { targetId }).catch(() => {});
  }
  return out.map(([name, problems]) => [`${label} ${name}`, problems]);
}

// ---------------------------------------------------------------- running them
const queue = sizes.flatMap((s) => THEMES.map((t) => [s, t])), done = new Array(queue.length);
let next = 0;
await Promise.all(Array.from({ length: Math.min(JOBS, queue.length) }, async () => {
  while (next < queue.length) { const i = next++; done[i] = await job(...queue[i]); for (const [label, problems] of done[i]) check(label, problems); }
}));
const failed = results.filter((r) => r.startsWith("FAIL")).length;
console.log(failed ? `${failed} of ${results.length} checks failed` : `all ${results.length} checks passed`);
ws.close();
quit(failed ? 1 : 0);
