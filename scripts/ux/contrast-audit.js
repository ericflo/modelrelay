// Runs in the page: every kind of visible text whose contrast against what is
// behind it is under WCAG AA (4.5:1, or 3:1 for large text), keyed by element
// and class. Passed to page.evaluate by contrast.js and contrast-states.js.
const audit = () => {
  const parse = (c) => { const m = c.match(/rgba?\(([^)]+)\)/); if (!m) return null; const p = m[1].split(/[ ,\/]+/).filter(Boolean).map(Number); return { r: p[0], g: p[1], b: p[2], a: p.length > 3 ? p[3] : 1 }; };
  const over = (top, under) => ({ r: top.r * top.a + under.r * (1 - top.a), g: top.g * top.a + under.g * (1 - top.a), b: top.b * top.a + under.b * (1 - top.a), a: 1 });
  const lum = (c) => { const f = (v) => { v /= 255; return v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4); }; return 0.2126 * f(c.r) + 0.7152 * f(c.g) + 0.0722 * f(c.b); };
  const ratio = (a, b) => { const x = lum(a), y = lum(b); return (Math.max(x, y) + 0.05) / (Math.min(x, y) + 0.05); };
  const bgOf = (n) => {
    const stack = [];
    for (let e = n; e; e = e.parentElement) {
      const cs = getComputedStyle(e);
      if (cs.backgroundImage && cs.backgroundImage !== 'none' && !stack.length) return null; // a gradient or picture: not judged
      const c = parse(cs.backgroundColor);
      if (c && c.a > 0) { stack.push(c); if (c.a >= 1) break; }
    }
    let base = { r: 255, g: 255, b: 255, a: 1 };
    for (let i = stack.length - 1; i >= 0; i--) base = over(stack[i], base);
    return base;
  };
  const found = {};
  const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
  let t;
  while ((t = walker.nextNode())) {
    const text = t.textContent.trim();
    if (text.length < 2) continue;
    const el = t.parentElement;
    if (!el || el.closest('[hidden], script, style, svg')) continue;
    const r = el.getBoundingClientRect();
    if (!r.width || !r.height) continue;
    const cs = getComputedStyle(el);
    if (cs.visibility === 'hidden' || Number(cs.opacity) === 0) continue;
    let op = 1; for (let e = el; e; e = e.parentElement) op *= Number(getComputedStyle(e).opacity);
    const bg = bgOf(el);
    if (!bg) continue;
    let fg = parse(cs.color); if (!fg) continue;
    fg = over({ r: fg.r, g: fg.g, b: fg.b, a: fg.a * op }, bg);
    const size = parseFloat(cs.fontSize), bold = Number(cs.fontWeight) >= 700;
    const large = size >= 24 || (size >= 18.66 && bold);
    const need = large ? 3 : 4.5;
    const got = ratio(fg, bg);
    if (got >= need - 0.05) continue;
    const disabled = el.closest(':disabled, [aria-disabled="true"]');
    if (disabled) continue;
    const key = (el.tagName + '.' + String(el.className).split(' ').slice(0, 2).join('.')).slice(0, 36);
    if (!found[key] || found[key].got > got) found[key] = { got: Math.round(got * 100) / 100, need, size: Math.round(size * 10) / 10, eg: text.slice(0, 28), n: (found[key] ? found[key].n : 0) };
    found[key].n = (found[key].n || 0) + 1;
  }
  return found;
};
module.exports = audit;
