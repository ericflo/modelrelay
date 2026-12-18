// The dashboard's shell: which page is showing, what the pages know of the
// relay, and the dialogs, menus and toasts they share.
//
// Everything the server sends is put on the page with textContent, never as
// markup.
(function() {
  'use strict';
  var cfg = window.__mrApp || {};
  var MR = window.MR = { cfg: cfg };

  // ── Building the page ──
  function el(tag, cls, text) {
    var node = document.createElement(tag);
    if (cls) node.className = cls;
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }
  function clear(node) {
    while (node.firstChild) node.removeChild(node.firstChild);
    return node;
  }
  function $(id) { return document.getElementById(id); }
  function button(label, cls, onClick) {
    var b = el('button', cls || 'btn btn-sm btn-secondary', label);
    b.type = 'button';
    if (onClick) b.addEventListener('click', onClick);
    return b;
  }
  var SVG_NS = 'http://www.w3.org/2000/svg';
  var ICONS = {
    copy: ['M5.5 5.5h6.5a1.5 1.5 0 0 1 1.5 1.5v5a1.5 1.5 0 0 1-1.5 1.5H7A1.5 1.5 0 0 1 5.5 12V5.5Z', 'M10.5 5.5V4A1.5 1.5 0 0 0 9 2.5H4A1.5 1.5 0 0 0 2.5 4v5A1.5 1.5 0 0 0 4 10.5h1.5'],
    more: ['M3.5 8h.01M8 8h.01M12.5 8h.01'],
    plus: ['M8 3v10M3 8h10'],
    check: ['M3 8.5l3.2 3.2L13 4.8'],
    x: ['M4 4l8 8M12 4l-8 8'],
    chevron: ['M6 4l4 4-4 4'],
    down: ['M4 6l4 4 4-4'],
    ext: ['M6.5 3.5H4A1.5 1.5 0 0 0 2.5 5v7A1.5 1.5 0 0 0 4 13.5h7a1.5 1.5 0 0 0 1.5-1.5V9.5', 'M9.5 2.5h4v4M13.5 2.5L7.5 8.5'],
    warn: ['M8 2.5l6 10.5H2L8 2.5Z', 'M8 6.5v3M8 11.2h.01'],
    info: ['M8 14A6 6 0 1 0 8 2a6 6 0 0 0 0 12Z', 'M8 7.2v3.6M8 5.2h.01'],
    alert: ['M8 14A6 6 0 1 0 8 2a6 6 0 0 0 0 12Z', 'M8 5v3.6M8 11h.01']
  };
  function icon(name) {
    var svg = document.createElementNS(SVG_NS, 'svg');
    svg.setAttribute('viewBox', '0 0 16 16');
    svg.setAttribute('fill', 'none');
    svg.setAttribute('stroke', 'currentColor');
    svg.setAttribute('stroke-width', name === 'more' ? '2.4' : '1.6');
    svg.setAttribute('stroke-linecap', 'round');
    svg.setAttribute('stroke-linejoin', 'round');
    svg.setAttribute('aria-hidden', 'true');
    (ICONS[name] || []).forEach(function(d) {
      var p = document.createElementNS(SVG_NS, 'path');
      p.setAttribute('d', d);
      svg.appendChild(p);
    });
    return svg;
  }
  MR.el = el; MR.clear = clear; MR.$ = $; MR.button = button; MR.icon = icon;

  // ── Saying numbers and times ──
  function nowSecs() { return Math.floor(Date.now() / 1000); }
  function money(usd) {
    var n = Number(usd) || 0;
    if (n > 0 && n < 0.01) return '<$0.01';
    if (n >= 1000) return '$' + Math.round(n).toLocaleString('en-US');
    return '$' + n.toFixed(2);
  }
  function rate(usd) {
    var n = Number(usd) || 0;
    return '$' + n.toFixed(n > 0 && n < 1 ? 3 : 2) + '/h';
  }
  function duration(secs) {
    secs = Math.max(0, Math.floor(Number(secs) || 0));
    if (secs < 60) return secs + 's';
    if (secs < 3600) return Math.floor(secs / 60) + 'm';
    // The smaller unit is left off when there is none of it: "2h", not "2h 0m".
    function two(big, bigUnit, small, smallUnit) { return big + bigUnit + (small ? ' ' + small + smallUnit : ''); }
    if (secs < 86400) return two(Math.floor(secs / 3600), 'h', Math.floor((secs % 3600) / 60), 'm');
    return two(Math.floor(secs / 86400), 'd', Math.floor((secs % 86400) / 3600), 'h');
  }
  // How long ago, to one unit: "3d ago" says as much as "3d 4h ago".
  function ago(ts) {
    if (!ts) return 'never';
    var secs = Math.max(0, nowSecs() - ts);
    if (secs < 60) return 'just now';
    if (secs < 3600) return Math.floor(secs / 60) + 'm ago';
    if (secs < 86400) return Math.floor(secs / 3600) + 'h ago';
    return Math.floor(secs / 86400) + 'd ago';
  }
  function clock(ts) {
    if (!ts) return '—';
    var d = new Date(ts * 1000);
    var time = d.toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit' });
    if (new Date().toDateString() === d.toDateString()) return time;
    return d.toLocaleDateString(undefined, { month: 'short', day: 'numeric' }) + ' ' + time;
  }
  function plural(n, one, many) { return n + ' ' + (n === 1 ? one : (many || one + 's')); }
  MR.fmt = { money: money, rate: rate, duration: duration, ago: ago, clock: clock, plural: plural, now: nowSecs };

  // ── Talking to the dashboard ──
  // Same origin, with the session cookie. A write carries the session's
  // CSRF token; nothing typed into the page is kept as a credential.
  async function api(method, url, body) {
    var headers = {};
    var opts = { method: method, headers: headers, credentials: 'same-origin' };
    if (body !== undefined) {
      headers['Content-Type'] = 'application/json';
      opts.body = JSON.stringify(body);
    }
    if (method !== 'GET' && cfg.csrfToken) headers['X-CSRF-Token'] = cfg.csrfToken;
    var resp = await fetch(url, opts);
    var text = await resp.text();
    var parsed = null;
    try { parsed = text ? JSON.parse(text) : null; } catch (_) {}
    if (!resp.ok) {
      var detail = parsed && parsed.error;
      var message = (detail && (detail.message || (typeof detail === 'string' ? detail : ''))) ||
        ('The relay answered HTTP ' + resp.status);
      var err = new Error(String(message));
      err.status = resp.status;
      throw err;
    }
    return parsed;
  }
  function fleet(method, path, body) {
    return api(method, String(cfg.fleetBase || '').replace(/\/+$/, '') + path, body);
  }
  MR.api = api; MR.fleet = fleet;

  // ── What the pages know of the relay ──
  // Each source is asked again when it is older than `every` and a page
  // that is showing needs it.
  var store = {};
  function source(name, every, load) {
    store[name] = { every: every, load: load, data: null, error: null, at: 0, loading: null, subs: [] };
  }
  // The relay lists machines in no particular order, and not the same one
  // twice: by name, so that a list does not shuffle each time it is fetched.
  function byName(a, b) {
    var x = String(a.worker_name || a.worker_id || ''), y = String(b.worker_name || b.worker_id || '');
    return x.localeCompare(y, undefined, { numeric: true }) || String(a.worker_id || '').localeCompare(String(b.worker_id || ''));
  }
  source('workers', 5000, function() {
    return api('GET', '/dashboard/workers').then(function(d) { return ((d && d.workers) || []).slice().sort(byName); });
  });
  source('stats', 5000, function() { return api('GET', '/dashboard/stats'); });
  source('routing', 5000, function() { return api('GET', '/dashboard/routing'); });
  source('models', 5000, function() { return fleet('GET', '/virtual-models'); });
  source('instances', 5000, function() {
    return fleet('GET', '/fleet/instances?include_ended=true&limit=300').then(function(d) { return (d && d.data) || []; });
  });
  source('leases', 5000, function() {
    return fleet('GET', '/fleet/leases').then(function(d) { return (d && d.data) || []; });
  });
  source('spend', 15000, function() { return fleet('GET', '/fleet/spend'); });
  source('events', 10000, function() {
    return fleet('GET', '/fleet/events?limit=120').then(function(d) { return (d && d.data) || []; });
  });
  source('settings', 60000, function() { return fleet('GET', '/fleet/settings'); });
  source('creds', 60000, function() {
    return fleet('GET', '/fleet/credentials').then(function(d) { return (d && d.data) || []; });
  });
  source('agentStatus', 5000, function() { return fleet('GET', '/workload/agent/status'); });
  source('agentHistory', 10000, function() { return fleet('GET', '/workload/agent/history?limit=25'); });
  source('workloadSnapshot', 10000, function() { return fleet('GET', '/workload/snapshot'); });

  function refresh(name) {
    var s = store[name];
    if (!s) return Promise.resolve(null);
    if (s.loading) return s.loading;
    s.loading = s.load().then(function(data) {
      s.data = data; s.error = null;
    }, function(err) {
      s.error = err;
    }).then(function() {
      s.at = Date.now(); s.loading = null;
      showDown();
      s.subs.slice().forEach(function(fn) { try { fn(s.data, s.error); } catch (e) { console.error(e); } });
      return s.data;
    });
    return s.loading;
  }
  MR.data = function(name) { return store[name] ? store[name].data : null; };
  MR.failure = function(name) { return store[name] ? store[name].error : null; };
  // An answer the relay will give again however often it is asked: this
  // account may not, or this relay has no such thing.
  function settled(err) { return !!err && (err.status === 401 || err.status === 403 || err.status === 404); }
  // Whether there is something to show for a source. A relay that did not
  // answer has not said "nothing": a page must not take that for an empty
  // account, so until it answers the source is still loading.
  MR.loaded = function(name) {
    var s = store[name];
    if (!s || !s.at) return false;
    return s.data !== null || !s.error || settled(s.error);
  };
  // The relay is not answering: what every page needs could not be fetched.
  MR.down = function() {
    return ['workers', 'routing'].some(function(name) {
      var s = store[name];
      return !!(s && needed().indexOf(name) >= 0 && s.error && !settled(s.error));
    });
  };
  MR.refresh = function(names) {
    return Promise.all([].concat(names).map(refresh));
  };
  MR.on = function(names, fn) {
    [].concat(names).forEach(function(name) { if (store[name]) store[name].subs.push(fn); });
  };

  // One line above every page while the relay is not answering, so that
  // figures that have stopped moving, or have not arrived, are explained.
  var downBar = null;
  function showDown() {
    var down = MR.down();
    if (!down && !downBar) return;
    if (!downBar) {
      var content = $('app-content');
      if (!content) return;
      downBar = el('div', 'app-down');
      downBar.setAttribute('role', 'status');
      downBar.appendChild(MR.icon ? MR.icon('alert') : el('span'));
      var text = el('div', 'app-down-text');
      text.appendChild(el('strong', null, 'The relay is not answering.'));
      text.appendChild(document.createTextNode(' Your machines and models cannot be shown or changed until it does. This page keeps trying.'));
      downBar.appendChild(text);
      content.insertBefore(downBar, content.firstChild);
    }
    downBar.hidden = !down;
  }

  // Pages say what they show; the shell keeps that fresh while they are up.
  var pages = {};
  MR.page = function(view, def) {
    if (!cfg.views || !cfg.views[view]) return;
    pages[view] = def;
    var queued = false;
    function draw() {
      queued = false;
      if (MR.view() !== view) return;
      try { def.render(); } catch (e) { console.error(e); }
    }
    def.draw = function() {
      if (queued) return;
      queued = true;
      (window.requestAnimationFrame || setTimeout)(draw);
    };
    MR.on(def.needs || [], def.draw);
    // The page on screen asks for what it shows as soon as it has said what
    // that is, rather than at the next round.
    if (MR.view() === view) setTimeout(function() { tick(false); def.draw(); }, 0);
  };
  function needed() {
    var names = (cfg.always || []).slice();
    var page = pages[MR.view()];
    if (page) (page.needs || []).forEach(function(n) { if (names.indexOf(n) < 0) names.push(n); });
    return names;
  }
  // What only the navigation counts is asked for less often than what the
  // page on screen is showing.
  var BACKGROUND = 20000;
  function tick(force) {
    if (document.hidden && !force) return;
    var now = Date.now();
    var page = pages[MR.view()];
    var showing = (page && page.needs) || [];
    needed().forEach(function(name) {
      var s = store[name];
      if (!s || s.loading) return;
      var wait = showing.indexOf(name) < 0 ? Math.max(s.every, BACKGROUND) : s.every;
      // A source the account may not use is not asked for every few seconds.
      if (s.error && (s.error.status === 401 || s.error.status === 403 || s.error.status === 404)) wait = 60000;
      if (force || !s.at || now - s.at >= wait) refresh(name);
    });
  }

  // ── Which page is showing ──
  var views = cfg.views || {};
  function viewOf(path) {
    path = path.replace(/\/+$/, '') || '/';
    for (var id in views) if (views[id].path === path) return id;
    return null;
  }
  MR.view = function() { return document.body.getAttribute('data-view'); };
  function show(id, push, hash) {
    if (!views[id]) return;
    document.body.setAttribute('data-view', id);
    Array.prototype.forEach.call(document.querySelectorAll('.view[data-view]'), function(section) {
      section.hidden = section.getAttribute('data-view') !== id;
    });
    Array.prototype.forEach.call(document.querySelectorAll('[data-view-link]'), function(link) {
      var on = link.getAttribute('data-view-link') === id;
      link.classList.toggle('is-active', on);
      if (on) link.setAttribute('aria-current', 'page'); else link.removeAttribute('aria-current');
    });
    var more = $('app-more-tab');
    if (more) more.classList.toggle('is-active', !document.querySelector('.app-tab[data-view-link="' + id + '"]'));
    document.title = views[id].label + ' — ModelRelay';
    if (push) {
      try { history.pushState({ view: id }, '', views[id].path + (hash || '')); } catch (_) {}
      window.scrollTo(0, 0);
    }
    closeSheet();
    try { window.dispatchEvent(new CustomEvent('mr:view', { detail: { view: id } })); } catch (_) {}
    if (pages[id] && pages[id].draw) pages[id].draw();
    tick(false);
    if (hash && hash.length > 1) {
      var target = document.getElementById(hash.slice(1));
      if (target) target.scrollIntoView({ block: 'start' });
    }
  }
  MR.go = function(id, hash) { show(id, true, hash || ''); };

  document.addEventListener('click', function(e) {
    if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
    var a = e.target.closest ? e.target.closest('a[href]') : null;
    if (!a || a.target === '_blank' || a.hasAttribute('download')) return;
    var url;
    try { url = new URL(a.href, location.href); } catch (_) { return; }
    if (url.origin !== location.origin) return;
    var id = viewOf(url.pathname);
    if (!id) return;
    e.preventDefault();
    if (id === MR.view() && url.hash === location.hash) { window.scrollTo(0, 0); closeSheet(); return; }
    show(id, true, url.hash);
  });
  window.addEventListener('popstate', function() {
    var id = viewOf(location.pathname);
    if (id) show(id, false, location.hash);
  });

  // Addresses from before each section had a page of its own.
  var OLD = { keys: 'keys', 'keys-section': 'keys', 'virtual-models': 'models', connect: 'keys', account: 'settings', accounts: 'accounts' };
  (function() {
    var hash = (location.hash || '').replace(/^#/, '');
    if (!hash || MR.view() !== 'overview' || !OLD[hash] || !views[OLD[hash]]) return;
    var id = OLD[hash];
    var to = hash === 'connect' ? '#connect' : '';
    try { history.replaceState({ view: id }, '', views[id].path + to); } catch (_) {}
    show(id, false, to);
  })();

  // ── The "More" sheet on a phone ──
  function closeSheet() {
    var sheet = $('app-more');
    if (sheet) sheet.hidden = true;
    var tab = $('app-more-tab');
    if (tab) tab.setAttribute('aria-expanded', 'false');
  }
  (function() {
    var tab = $('app-more-tab');
    var sheet = $('app-more');
    if (!tab || !sheet) return;
    tab.addEventListener('click', function() {
      sheet.hidden = !sheet.hidden;
      tab.setAttribute('aria-expanded', sheet.hidden ? 'false' : 'true');
    });
    sheet.addEventListener('click', function(e) { if (e.target === sheet) closeSheet(); });
  })();

  // ── Light and dark ──
  function effectiveTheme() {
    var attr = document.documentElement.getAttribute('data-theme');
    if (attr === 'light' || attr === 'dark') return attr;
    return window.matchMedia && window.matchMedia('(prefers-color-scheme: light)').matches ? 'light' : 'dark';
  }
  // What was chosen, or 'system' when nothing was.
  function chosenTheme() {
    var attr = document.documentElement.getAttribute('data-theme');
    return attr === 'light' || attr === 'dark' ? attr : 'system';
  }
  function showTheme() {
    var chosen = chosenTheme();
    Array.prototype.forEach.call(document.querySelectorAll('[data-theme-set]'), function(b) {
      b.setAttribute('aria-pressed', b.getAttribute('data-theme-set') === chosen ? 'true' : 'false');
    });
  }
  function setTheme(next) {
    if (next === 'light' || next === 'dark') {
      document.documentElement.setAttribute('data-theme', next);
      try { localStorage.setItem('mr_theme', next); } catch (_) {}
    } else {
      document.documentElement.removeAttribute('data-theme');
      try { localStorage.removeItem('mr_theme'); } catch (_) {}
    }
    showTheme();
  }
  Array.prototype.forEach.call(document.querySelectorAll('.js-theme-toggle'), function(toggle) {
    toggle.addEventListener('click', function() { setTheme(effectiveTheme() === 'light' ? 'dark' : 'light'); });
  });
  document.addEventListener('click', function(e) {
    var b = e.target.closest ? e.target.closest('[data-theme-set]') : null;
    if (b) setTheme(b.getAttribute('data-theme-set'));
  });
  showTheme();

  // ── Toasts ──
  function toast(message, isError) {
    var box = $('app-toasts');
    if (!box) return;
    var node = el('div', 'toast' + (isError ? ' err' : ''), message);
    node.setAttribute('role', isError ? 'alert' : 'status');
    box.appendChild(node);
    while (box.children.length > 4) box.removeChild(box.firstChild);
    // Something that could not be done stays until it has been read.
    var gone = function() { if (node.parentNode) node.parentNode.removeChild(node); };
    if (isError) {
      var close = el('button', 'toast-close');
      close.type = 'button';
      close.setAttribute('aria-label', 'Dismiss');
      close.appendChild(icon('x'));
      close.addEventListener('click', gone);
      node.appendChild(close);
    }
    setTimeout(gone, isError ? 20000 : 4500);
  }
  MR.toast = toast;
  // What the form that led to this page did.
  if (cfg.notice && cfg.notice.text) toast(cfg.notice.text, !!cfg.notice.error);

  // Send a form the page has no markup for: submit(action, { name: value }).
  // The page that answers says what happened.
  MR.submit = function(action, fields) {
    var form = el('form');
    form.method = 'POST';
    form.action = action;
    form.hidden = true;
    var all = Object.assign({ _csrf: cfg.csrfToken || '' }, fields || {});
    Object.keys(all).forEach(function(name) {
      if (all[name] === undefined || all[name] === null) return;
      var input = el('input');
      input.type = 'hidden';
      input.name = name;
      input.value = String(all[name]);
      form.appendChild(input);
    });
    document.body.appendChild(form);
    form.submit();
  };

  // "Show what I type", for the passwords of the form it is in.
  document.addEventListener('change', function(e) {
    var box = e.target;
    if (!box || !box.hasAttribute || !box.hasAttribute('data-show-passwords') || !box.form) return;
    Array.prototype.forEach.call(box.form.querySelectorAll('input[autocomplete$="-password"]'), function(input) {
      input.type = box.checked ? 'text' : 'password';
    });
  });

  // ── Copying ──
  function copyText(text) {
    if (navigator.clipboard && navigator.clipboard.writeText) return navigator.clipboard.writeText(text);
    return new Promise(function(resolve, reject) {
      var ta = el('textarea');
      ta.value = text;
      ta.style.position = 'fixed'; ta.style.opacity = '0';
      document.body.appendChild(ta);
      ta.select();
      try { document.execCommand('copy'); resolve(); } catch (e) { reject(e); }
      document.body.removeChild(ta);
    });
  }
  MR.copy = function(text, what) {
    return copyText(text).then(function() { toast((what || 'Copied') + '.', false); },
      function() { toast('Could not copy. Select the text and copy it yourself.', true); });
  };
  document.addEventListener('click', function(e) {
    var btn = e.target.closest ? e.target.closest('[data-copy-target],[data-copy-text]') : null;
    if (!btn) return;
    var text = btn.getAttribute('data-copy-text');
    if (text === null) {
      var source = $(btn.getAttribute('data-copy-target'));
      if (!source) return;
      text = source.getAttribute('data-full') || source.textContent || '';
    }
    text = text.trim();
    if (!text) return;
    copyText(text).then(function() {
      btn.classList.add('copied');
      var plain = !btn.firstElementChild;
      var prev = btn.textContent;
      if (plain) btn.textContent = 'Copied';
      else toast((btn.getAttribute('data-copy-what') || 'Copied') + '.', false);
      setTimeout(function() {
        btn.classList.remove('copied');
        if (plain) btn.textContent = prev;
      }, 1500);
    }, function() { toast('Could not copy. Select the text and copy it yourself.', true); });
  });

  // ── Dialogs ──
  var openDialogs = [];
  function focusable(root) {
    return Array.prototype.filter.call(
      root.querySelectorAll('a[href], button:not([disabled]), input:not([disabled]):not([type=hidden]), select:not([disabled]), textarea:not([disabled]), summary, [tabindex]:not([tabindex="-1"])'),
      function(node) { return node.offsetParent !== null; });
  }
  // dialog({ title, sub, body: Node, size: 'md'|'lg', actions: [{label, cls, onClick(dlg), primary}], onClose })
  function dialog(opts) {
    var before = document.activeElement;
    var backdrop = el('div', 'dlg-backdrop');
    var box = el('div', 'dlg' + (opts.size ? ' ' + opts.size : ''));
    box.setAttribute('role', opts.alert ? 'alertdialog' : 'dialog');
    box.setAttribute('aria-modal', 'true');
    var head = el('div', 'dlg-head');
    var titles = el('div');
    var title = el('h2', 'dlg-title', opts.title);
    title.id = 'dlg-title-' + (openDialogs.length + 1);
    box.setAttribute('aria-labelledby', title.id);
    titles.appendChild(title);
    if (opts.sub) titles.appendChild(el('p', 'dlg-sub', opts.sub));
    head.appendChild(titles);
    var close = el('button', 'dlg-close', '×');
    close.type = 'button';
    close.setAttribute('aria-label', 'Close');
    head.appendChild(close);
    box.appendChild(head);
    var error = el('div', 'callout err dlg-error');
    error.hidden = true;
    error.setAttribute('role', 'alert');
    box.appendChild(error);
    var body = el('div', 'dlg-body');
    if (opts.body) body.appendChild(opts.body);
    box.appendChild(body);
    var foot = el('div', 'dlg-foot');
    box.appendChild(foot);
    backdrop.appendChild(box);

    var dlg = {
      node: box, body: body, foot: foot, closed: false,
      // error('what is wrong', field) — says it at the top of the dialog and,
      // given the field at fault, marks it and puts the keyboard in it. A
      // field in a closed section is shown first. error('') clears both.
      error: function(message, field) {
        error.textContent = message || '';
        error.hidden = !message;
        Array.prototype.forEach.call(box.querySelectorAll('[aria-invalid]'), function(n) { n.removeAttribute('aria-invalid'); });
        if (!message) return;
        if (field && field.focus) {
          for (var up = field.parentNode; up && up !== box; up = up.parentNode) {
            if (up.tagName === 'DETAILS') up.open = true;
          }
          field.setAttribute('aria-invalid', 'true');
          field.focus();
          // Typing in it again takes the complaint away with the mark.
          var mend = function() {
            field.removeEventListener('input', mend);
            field.removeAttribute('aria-invalid');
            if (error.textContent === message) { error.textContent = ''; error.hidden = true; }
          };
          field.addEventListener('input', mend);
        }
        error.scrollIntoView({ block: 'nearest' });
      },
      close: function(result) {
        if (dlg.closed) return;
        dlg.closed = true;
        document.removeEventListener('keydown', onKey, true);
        if (backdrop.parentNode) backdrop.parentNode.removeChild(backdrop);
        openDialogs.splice(openDialogs.indexOf(dlg), 1);
        if (!openDialogs.length) document.body.style.overflow = '';
        refocus(before);
        if (opts.onClose) opts.onClose(result);
      }
    };
    (opts.actions || []).forEach(function(action) {
      if (action.spacer) { foot.appendChild(el('span', 'spacer')); return; }
      var b = button(action.label, action.cls || (action.primary ? 'btn btn-sm' : 'btn btn-sm btn-secondary'), function() {
        if (action.onClick) action.onClick(dlg, b); else dlg.close();
      });
      if (action.primary) b.setAttribute('data-primary', '');
      foot.appendChild(b);
    });
    if (!(opts.actions || []).length) foot.hidden = true;

    function onKey(e) {
      if (openDialogs[openDialogs.length - 1] !== dlg) return;
      if (e.key === 'Escape') { e.preventDefault(); e.stopPropagation(); dlg.close(); return; }
      if (e.key !== 'Tab') return;
      var items = focusable(box);
      if (!items.length) return;
      var first = items[0], last = items[items.length - 1];
      if (e.shiftKey && document.activeElement === first) { e.preventDefault(); last.focus(); }
      else if (!e.shiftKey && document.activeElement === last) { e.preventDefault(); first.focus(); }
      else if (!box.contains(document.activeElement)) { e.preventDefault(); first.focus(); }
    }
    document.addEventListener('keydown', onKey, true);
    close.addEventListener('click', function() { dlg.close(); });
    backdrop.addEventListener('mousedown', function(e) { if (e.target === backdrop) dlg.close(); });

    document.body.appendChild(backdrop);
    document.body.style.overflow = 'hidden';
    openDialogs.push(dlg);
    var want = opts.focus || body.querySelector('[autofocus]') || (opts.alert ? foot.querySelector('button') : null) ||
      focusable(body)[0] || foot.querySelector('[data-primary]') || close;
    if (want && want.focus) want.focus();
    return dlg;
  }
  MR.dialog = dialog;
  MR.dialogOpen = function() { return openDialogs.length > 0; };

  // confirm({ title, body, confirm: 'Delete', danger: true }) → Promise<boolean>
  MR.confirm = function(opts) {
    return new Promise(function(resolve) {
      var answered = false;
      var text = el('div', null, opts.body || '');
      dialog({
        title: opts.title, body: text, alert: true,
        actions: [
          { label: opts.cancel || 'Cancel' },
          { label: opts.confirm || 'Confirm', cls: opts.danger ? 'btn btn-sm btn-danger' : 'btn btn-sm', primary: true,
            onClick: function(dlg) { answered = true; dlg.close(); } }
        ],
        onClose: function() { resolve(answered); }
      });
    });
  };

  // A form that asks first: <form data-confirm="…" data-confirm-title="…" data-confirm-label="…">
  document.addEventListener('submit', function(e) {
    var form = e.target;
    if (!form || !form.getAttribute || !form.hasAttribute('data-confirm') || form.__mrConfirmed) return;
    e.preventDefault();
    MR.confirm({
      title: form.getAttribute('data-confirm-title') || 'Are you sure?',
      body: form.getAttribute('data-confirm'),
      confirm: form.getAttribute('data-confirm-label') || 'Confirm',
      danger: !form.hasAttribute('data-confirm-safe')
    }).then(function(ok) {
      if (!ok) return;
      form.__mrConfirmed = true;
      form.submit();
    });
  });

  // ── Menus ──
  var openMenu = null;
  // Give the keyboard back to what had it. A list is redrawn every few
  // seconds, so the button that opened a menu or a dialog may have been
  // replaced by one just like it: that one takes the focus, and it is never
  // left at the top of the page.
  function current(node) {
    if (!node || document.contains(node)) return node || null;
    if (node.id) return document.getElementById(node.id);
    var label = node.getAttribute && node.getAttribute('aria-label');
    if (!label) return null;
    return Array.prototype.filter.call(document.getElementsByTagName(node.tagName), function(n) {
      return n.getAttribute('aria-label') === label && n.className === node.className;
    })[0] || null;
  }
  function refocus(node) {
    node = current(node);
    if (node && node.focus) node.focus();
  }
  MR.refocus = refocus;

  function closeMenu() {
    if (!openMenu) return;
    var m = openMenu;
    openMenu = null;
    if (m.node.parentNode) m.node.parentNode.removeChild(m.node);
    var was = current(m.anchor) || m.anchor;
    was.setAttribute('aria-expanded', 'false');
    document.removeEventListener('mousedown', m.onDown, true);
    document.removeEventListener('keydown', m.onKey, true);
    window.removeEventListener('scroll', m.place, true);
    window.removeEventListener('resize', m.place);
  }
  // menu(anchor, [{ label, onClick, danger, disabled } | { sep: true }])
  MR.menu = function(anchor, items) {
    if (openMenu && current(openMenu.anchor) === anchor) { closeMenu(); return; }
    closeMenu();
    var node = el('div', 'menu');
    node.setAttribute('role', 'menu');
    items.forEach(function(item) {
      if (!item) return;
      if (item.sep) { node.appendChild(el('div', 'menu-sep')); return; }
      var b = el('button', 'menu-item' + (item.danger ? ' danger' : ''), item.label);
      b.type = 'button';
      b.setAttribute('role', 'menuitem');
      if (item.disabled) b.disabled = true;
      b.addEventListener('click', function() { closeMenu(); refocus(anchor); item.onClick(); });
      node.appendChild(b);
    });
    document.body.appendChild(node);
    // The menu stays with its button as the page scrolls, and closes only
    // once the button has left the screen. A list that is redrawn under an
    // open menu leaves the menu open.
    function place() {
      if (!document.contains(anchor)) {
        // Redrawn: the menu goes on with the button that took its place.
        var now = current(anchor);
        if (!now) return;
        anchor = entry.anchor = now;
        anchor.setAttribute('aria-expanded', 'true');
      }
      var a = anchor.getBoundingClientRect();
      if (a.bottom < 0 || a.top > window.innerHeight) { closeMenu(); return; }
      var m = node.getBoundingClientRect();
      var left = Math.min(Math.max(8, a.right - m.width), window.innerWidth - m.width - 8);
      var top = a.bottom + 4;
      if (top + m.height > window.innerHeight - 8) top = Math.max(8, a.top - m.height - 4);
      node.style.left = left + 'px';
      node.style.top = top + 'px';
    }
    place();
    anchor.setAttribute('aria-expanded', 'true');
    var entry = {
      node: node, anchor: anchor, place: place,
      onDown: function(e) { if (!node.contains(e.target) && !anchor.contains(e.target)) closeMenu(); },
      onKey: function(e) {
        var list = Array.prototype.slice.call(node.querySelectorAll('.menu-item:not(:disabled)'));
        var at = list.indexOf(document.activeElement);
        if (e.key === 'Escape') { e.preventDefault(); e.stopPropagation(); closeMenu(); refocus(anchor); }
        else if (e.key === 'Tab') closeMenu();
        else if (!list.length) return;
        else if (e.key === 'ArrowDown') { e.preventDefault(); list[(at + 1) % list.length].focus(); }
        else if (e.key === 'ArrowUp') { e.preventDefault(); list[(at - 1 + list.length) % list.length].focus(); }
        else if (e.key === 'Home') { e.preventDefault(); list[0].focus(); }
        else if (e.key === 'End') { e.preventDefault(); list[list.length - 1].focus(); }
      }
    };
    openMenu = entry;
    document.addEventListener('mousedown', entry.onDown, true);
    document.addEventListener('keydown', entry.onKey, true);
    window.addEventListener('scroll', place, true);
    window.addEventListener('resize', place);
    var first = node.querySelector('.menu-item:not(:disabled)');
    if (first) first.focus();
  };
  // A "⋯" button that opens a menu built when it is pressed.
  MR.kebab = function(label, build) {
    var b = el('button', 'kebab');
    b.type = 'button';
    b.setAttribute('aria-label', label);
    b.setAttribute('aria-haspopup', 'menu');
    b.setAttribute('aria-expanded', 'false');
    b.appendChild(icon('more'));
    b.addEventListener('click', function(e) { e.stopPropagation(); MR.menu(b, build()); });
    return b;
  };

  // ── A tooltip: for marks on a chart, and for icons that stand alone ──
  // It sits above what it names, or beside it when `beside` is set.
  var tipNode = null;
  MR.tip = {
    show: function(target, value, lines, beside) {
      if (!tipNode) {
        tipNode = el('div', 'tip');
        tipNode.setAttribute('role', 'tooltip');
        document.body.appendChild(tipNode);
      }
      clear(tipNode);
      tipNode.appendChild(el('strong', null, value));
      (lines || []).forEach(function(line) { tipNode.appendChild(el('div', null, line)); });
      tipNode.hidden = false;
      var box = target.getBoundingClientRect();
      var mine = tipNode.getBoundingClientRect();
      var left = Math.min(Math.max(8, box.left + box.width / 2 - mine.width / 2), window.innerWidth - mine.width - 8);
      var top = box.top - mine.height - 8;
      if (top < 8) top = box.bottom + 8;
      if (beside) {
        left = box.right + 10;
        top = Math.min(Math.max(8, box.top + box.height / 2 - mine.height / 2), window.innerHeight - mine.height - 8);
      }
      tipNode.style.left = left + 'px';
      tipNode.style.top = top + 'px';
    },
    hide: function() { if (tipNode) tipNode.hidden = true; }
  };
  window.addEventListener('scroll', MR.tip.hide, true);

  // On the icon rail a section is only its icon. Its name, and what it
  // counts, show beside it for a mouse over it or the keyboard on it.
  (function() {
    var side = document.querySelector('.app-side');
    var rail = window.matchMedia ? window.matchMedia('(min-width: 768px) and (max-width: 1099px)') : null;
    if (!side || !rail) return;
    var over = null;
    function item(node) { return node && node.closest ? node.closest('.app-nav-item') : null; }
    function name(a) {
      var label = a.querySelector('.app-nav-label');
      var count = a.querySelector('.app-nav-count');
      var lines = count && count.textContent ? [count.textContent] : [];
      if (a.target === '_blank') lines.push('Opens in a new tab');
      MR.tip.show(a, label ? label.textContent : '', lines, true);
    }
    function leave() { if (over) { over = null; MR.tip.hide(); } }
    side.addEventListener('pointerover', function(e) {
      if (!rail.matches || e.pointerType !== 'mouse') return;
      var a = item(e.target);
      if (a === over) return;
      over = a;
      if (a) name(a); else MR.tip.hide();
    });
    side.addEventListener('pointerleave', leave);
    side.addEventListener('click', leave);
    side.addEventListener('focusin', function(e) {
      var a = item(e.target);
      if (!rail.matches || !a || !a.matches(':focus-visible')) return;
      over = a;
      name(a);
    });
    side.addEventListener('focusout', leave);
  })();

  // ── Keeping it fresh ──
  document.addEventListener('visibilitychange', function() { if (!document.hidden) tick(false); });
  setInterval(function() { tick(false); }, 1000);
  // What the navigation counts is asked for at once. A page asks for what
  // it shows when it registers, which is after this script.
  setTimeout(function() { tick(false); }, 0);
})();
