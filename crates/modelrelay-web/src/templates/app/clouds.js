// GPU Clouds: the keys virtual models rent machines with.
(function() {
  'use strict';
  var MR = window.MR, L = MR && MR.lib;
  if (!MR || !L) return;
  var root = L.mount('clouds');
  if (!root) return;
  var el = MR.el, fmt = MR.fmt;
  var SOURCES = ['creds', 'models'];
  // Where each cloud hands out its keys.
  var KEY_PAGES = {
    runpod: 'https://www.runpod.io/console/user/settings',
    vast: 'https://cloud.vast.ai/manage-keys/',
    salad: 'https://portal.salad.com/api-key',
    huggingface: 'https://huggingface.co/settings/tokens'
  };

  var notice = el('div');
  var clouds = L.panel({ title: 'Clouds', sub: 'The relay takes the cheapest machine that fits, from any cloud here with a working key.' });
  var extras = L.panel({ title: 'Model downloads', sub: 'For models that need signing in to download.' });
  var built = false;
  function build() {
    if (built) return;
    built = true;
    MR.clear(root);
    [notice, clouds.node, extras.node].forEach(function(n) { root.appendChild(n); });
  }

  function path(c) { return '/fleet/credentials/' + encodeURIComponent(c.provider); }
  function find(provider) {
    return (MR.data('creds') || []).filter(function(c) { return c.provider === provider; })[0] || null;
  }
  function isCloud(c) { return c.provider !== 'huggingface'; }

  function state(c) {
    if (!c.configured) return ['off', 'Not connected'];
    if (!c.enabled) return ['warn', 'Paused'];
    if (c.last_check && !c.last_check.ok) return ['err', 'Key not working'];
    if (c.last_check) return ['ok', isCloud(c) ? 'Connected' : 'Working'];
    return ['busy', 'Not checked yet'];
  }

  function field(id, label, opts) {
    var wrap = el('div', 'field');
    var lab = el('label', null, label);
    lab.htmlFor = id;
    wrap.appendChild(lab);
    var input = el('input', 'input' + (opts.mono ? ' mono' : ''));
    input.id = id;
    input.type = opts.type || 'text';
    input.autocomplete = 'off';
    input.spellcheck = false;
    input.setAttribute('autocapitalize', 'off');
    if (opts.placeholder) input.placeholder = opts.placeholder;
    if (opts.value) input.value = opts.value;
    wrap.appendChild(input);
    if (opts.help) wrap.appendChild(opts.help instanceof Node ? opts.help : el('div', 'field-help', opts.help));
    return { node: wrap, input: input };
  }

  // Storing a key, or replacing the one that is stored.
  function connect(c) {
    var body = el('form', 'stack-sm');
    body.noValidate = true;
    var help = el('div', 'field-help');
    help.appendChild(document.createTextNode(c.configured
      ? 'The stored key ends ' + (c.key_hint || '').replace(/^…/, '') + '. Leave this empty to keep it.'
      : 'Stored on the relay and never shown again.'));
    if (KEY_PAGES[c.provider]) {
      help.appendChild(document.createTextNode(' '));
      var where = L.link(KEY_PAGES[c.provider], 'Get one from ' + c.title);
      where.target = '_blank';
      where.rel = 'noopener';
      help.appendChild(where);
      help.appendChild(document.createTextNode('.'));
    }
    var key = field('cloud-key', isCloud(c) ? 'API key' : 'Access token', { type: 'password', mono: true, help: help,
      placeholder: c.configured ? 'Keep the stored key' : '' });
    body.appendChild(key.node);
    var org = null, project = null;
    if (c.provider === 'salad') {
      org = field('cloud-org', 'Organization', { value: c.organization, help: 'The organization’s name as it appears in SaladCloud addresses.' });
      project = field('cloud-project', 'Project', { value: c.project, help: 'Machines are rented inside this project.' });
      body.appendChild(org.node);
      body.appendChild(project.node);
    }
    if (c.note) body.appendChild(el('div', 'callout', c.note));

    var dlg;
    function save(button) {
      var payload = { enabled: c.configured ? c.enabled : true };
      var typed = key.input.value.trim();
      if (typed) payload.api_key = typed;
      if (!c.configured && !typed) { dlg.error('Paste the ' + c.title + ' key first.'); key.input.focus(); return; }
      if (org) {
        payload.organization = org.input.value.trim();
        payload.project = project.input.value.trim();
        if (!payload.organization || !payload.project) {
          dlg.error('SaladCloud needs an organization and a project along with the key.');
          (payload.organization ? project : org).input.focus();
          return;
        }
      }
      dlg.error('');
      button.disabled = true;
      button.textContent = 'Checking…';
      MR.fleet('PUT', path(c), payload).then(function() {
        return MR.fleet('POST', path(c) + '/verify').catch(function() { return null; });
      }).then(function() {
        return MR.refresh(SOURCES);
      }).then(function() {
        var now = find(c.provider);
        if (now && now.last_check && !now.last_check.ok) {
          // Stored, and its check failed: stay here so it can be fixed.
          dlg.error('The key was stored, but it is not working: ' + now.last_check.message);
          c = now;
          button.disabled = false;
          button.textContent = 'Save and check';
          key.input.select();
          return;
        }
        dlg.close();
        MR.toast(c.title + (isCloud(c) ? ' is connected.' : ' token saved.'), false);
      }, function(e) {
        dlg.error(e.message);
        button.disabled = false;
        button.textContent = 'Save and check';
      });
    }
    dlg = MR.dialog({
      title: (c.configured ? 'Update ' : 'Connect ') + c.title,
      sub: isCloud(c) ? 'Machines for virtual models can then be rented from ' + c.title + '.'
        : 'Given to rented machines as HF_TOKEN, for gated and private models.',
      body: body,
      actions: [
        { label: 'Cancel' },
        { label: 'Save and check', primary: true, onClick: function(d, button) { save(button); } }
      ]
    });
    body.addEventListener('submit', function(e) {
      e.preventDefault();
      save(dlg.foot.querySelector('[data-primary]'));
    });
    // Enter in a field saves, as a form does.
    var submit = el('button');
    submit.type = 'submit';
    submit.hidden = true;
    body.appendChild(submit);
  }

  function check(c) {
    MR.toast('Checking the ' + c.title + ' key…', false);
    MR.fleet('POST', path(c) + '/verify').catch(function(e) { return { failed: e }; }).then(function(got) {
      return MR.refresh(SOURCES).then(function() {
        var now = find(c.provider);
        if (got && got.failed && !(now && now.last_check)) { MR.toast(got.failed.message, true); return; }
        if (now && now.last_check && !now.last_check.ok) MR.toast(c.title + '’s key is not working: ' + now.last_check.message, true);
        else MR.toast(c.title + ' accepted the key.', false);
      });
    });
  }
  function pause(c, on) {
    L.act(function() { return MR.fleet('PUT', path(c), { enabled: on, organization: c.organization, project: c.project }); },
      on ? 'Renting from ' + c.title + ' again.' : 'Nothing more is rented from ' + c.title + '.', SOURCES);
  }
  function remove(c) {
    MR.confirm({
      title: 'Remove the ' + c.title + ' key?',
      body: isCloud(c)
        ? 'Nothing more is rented from ' + c.title + ' until a key is stored again. Machines already rented there are ended.'
        : 'Rented machines can no longer download gated or private models.',
      confirm: 'Remove key', danger: true
    }).then(function(sure) {
      if (sure) L.act(function() { return MR.fleet('DELETE', path(c)); }, 'Removed the ' + c.title + ' key.', SOURCES);
    });
  }

  function row(c) {
    var st = state(c);
    var node = el('div', 'row cloud-row');
    var main = el('div', 'row-main');
    var title = el('div', 'row-title');
    title.appendChild(el('span', null, c.title));
    title.appendChild(L.status(st[0], st[1]));
    main.appendChild(title);
    if (c.configured) {
      var facts = [];
      if (c.key_hint) facts.push('Key ' + c.key_hint);
      if (c.organization) facts.push(c.organization + (c.project ? ' / ' + c.project : ''));
      if (c.last_check && c.last_check.balance_usd !== undefined && c.last_check.balance_usd !== null) {
        facts.push('balance ' + fmt.money(c.last_check.balance_usd));
      }
      if (c.last_check) facts.push('checked ' + fmt.ago(c.last_check.checked_at));
      if (facts.length) main.appendChild(el('div', 'cloud-line', facts.join(' · ')));
      if (c.last_check && !c.last_check.ok) main.appendChild(el('div', 'cloud-line err', L.sentence(c.last_check.message)));
    }
    if (c.note) main.appendChild(el('div', 'cloud-line note', c.note));
    node.appendChild(main);
    var side = el('div', 'row-side');
    if (!c.configured) {
      side.appendChild(MR.button('Connect', 'btn btn-sm', function() { connect(c); }));
    } else {
      if (c.last_check && !c.last_check.ok) side.appendChild(MR.button('Fix key', 'btn btn-sm', function() { connect(c); }));
      side.appendChild(MR.kebab('Actions for ' + c.title, function() {
        return [
          { label: 'Replace key…', onClick: function() { connect(c); } },
          { label: 'Check key now', onClick: function() { check(c); } },
          isCloud(c) ? { label: c.enabled ? 'Pause renting here' : 'Resume renting here', onClick: function() { pause(c, !c.enabled); } } : null,
          { sep: true },
          { label: 'Remove key', danger: true, onClick: function() { remove(c); } }
        ];
      }));
    }
    node.appendChild(side);
    return node;
  }

  function render() {
    build();
    var creds = MR.data('creds');
    var fleet = L.fleetProblem();
    var beat = L.beat();
    if ((fleet && fleet.missing) || (!creds && MR.failure('creds') && MR.failure('creds').status === 404)) {
      L.draw(notice, ['missing'], function() {
        return L.callout('', null, (fleet && fleet.text) || 'This relay does not have virtual models. Update modelrelay-server to use them.');
      });
      clouds.node.hidden = extras.node.hidden = true;
      return;
    }
    clouds.node.hidden = false;
    var list = (creds || []).filter(isCloud);
    var others = (creds || []).filter(function(c) { return !isCloud(c); });
    var working = list.filter(function(c) { return c.configured && c.enabled && !(c.last_check && !c.last_check.ok); });
    L.draw(notice, [fleet, !!creds, working.length], function() {
      var out = [];
      if (fleet) out.push(L.callout('warn', 'Nothing will be rented yet.', fleet.text));
      if (creds && !working.length) {
        out.push(L.callout('', 'No cloud is connected.', 'Connect at least one to use virtual models. With more than one, each rental goes to whichever is cheapest at that moment.'));
      }
      return out;
    });
    clouds.count(working.length);
    L.draw(clouds.body, [list, !!creds, !!MR.failure('creds'), beat], function() {
      if (!creds) return MR.failure('creds') ? L.empty(null, 'Could not load the clouds just now.') : L.skeleton();
      var rows = el('div', 'rows');
      // Connected first, then the rest, each in the relay's own order.
      list.filter(function(c) { return c.configured; }).concat(list.filter(function(c) { return !c.configured; }))
        .forEach(function(c) { rows.appendChild(row(c)); });
      return rows;
    });
    extras.node.hidden = !others.length;
    L.draw(extras.body, [others, beat], function() {
      var rows = el('div', 'rows');
      others.forEach(function(c) { rows.appendChild(row(c)); });
      return rows;
    });
  }

  MR.page('clouds', { needs: ['creds', 'models'], render: render });
})();
