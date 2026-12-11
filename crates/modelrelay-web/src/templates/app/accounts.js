// Accounts: what an administrator can do to one. Each row says whose it is;
// its menu, and the forms the menu opens, are made here. What a form does
// is said by the page that answers it.
(function() {
  'use strict';
  var MR = window.MR, L = MR && MR.lib;
  if (!MR || !L) return;
  var list = document.getElementById('accounts-list');
  if (!list) return;
  var el = MR.el;
  var minChars = Number(list.getAttribute('data-min-password')) || 8;
  // Where the dashboard takes what is done to an account: the page says.
  var base = list.getAttribute('data-actions') || '';
  function send(what, account, fields) {
    MR.submit(base + (account ? '/' + account.id : '') + '/' + what, fields || {});
  }

  // A password to pass on: typed, or made here. It is shown, since whoever
  // types it has to give it to someone.
  function passwordField(label) {
    var input = L.input('', { mono: true });
    input.setAttribute('autocomplete', 'off');
    var pair = el('div', 'input-pair');
    pair.appendChild(input);
    pair.appendChild(MR.button('Make one', 'btn btn-sm btn-secondary', function() {
      var letters = 'abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789';
      var picks = new Uint32Array(20);
      window.crypto.getRandomValues(picks);
      input.value = Array.prototype.map.call(picks, function(n) { return letters.charAt(n % letters.length); }).join('');
      input.focus();
      input.select();
    }));
    pair.appendChild(MR.button('Copy', 'btn btn-sm btn-ghost', function() {
      if (input.value) MR.copy(input.value, 'Copied the password');
    }));
    input.__wrap = pair;
    var field = L.field(label, input, 'At least ' + minChars + ' characters. It is not shown again, so pass it on now. Its owner can change it after signing in.');
    return { field: field, input: input };
  }
  function passwordProblem(value) {
    return value.length < minChars ? 'A password needs at least ' + minChars + ' characters.' : '';
  }
  function sending(button) {
    button.disabled = true;
    button.textContent = 'Saving…';
  }

  function newAccount() {
    var body = el('div', 'stack-sm');
    var email = L.input('', { type: 'email', placeholder: 'them@example.com' });
    body.appendChild(L.field('Email', email));
    var password = passwordField('Password');
    body.appendChild(password.field);
    var admin = L.check('Administrator: can make and remove accounts', false);
    body.appendChild(admin);
    MR.dialog({
      title: 'New account',
      sub: 'It starts with one API key, and with nothing of any other account’s.',
      size: 'md', body: body, focus: email,
      actions: [{ label: 'Cancel' }, { label: 'Make account', primary: true, onClick: function(dlg, button) {
        var address = email.value.trim();
        if (!address || address.indexOf('@') < 1) { dlg.error('Enter the email address the account signs in with.'); email.focus(); return; }
        var problem = passwordProblem(password.input.value);
        if (problem) { dlg.error(problem); password.input.focus(); return; }
        sending(button);
        send('create', null, { email: address, password: password.input.value, admin: admin.__box.checked ? 'true' : undefined });
      } }]
    });
  }

  function setPassword(account) {
    var body = el('div', 'stack-sm');
    var password = passwordField('New password');
    body.appendChild(password.field);
    MR.dialog({
      title: 'New password for ' + account.email,
      sub: 'For someone who has lost theirs. The old one stops working.',
      size: 'md', body: body, focus: password.input,
      actions: [{ label: 'Cancel' }, { label: 'Set password', primary: true, onClick: function(dlg, button) {
        var problem = passwordProblem(password.input.value);
        if (problem) { dlg.error(problem); password.input.focus(); return; }
        sending(button);
        send('password', account, { password: password.input.value });
      } }]
    });
  }

  function setAdmin(account, on) {
    MR.confirm({
      title: on ? 'Make ' + account.email + ' an administrator?' : 'Stop ' + account.email + ' being an administrator?',
      body: on
        ? 'An administrator can make and remove accounts, set their passwords, and open or close registration.'
        : (account.me ? 'You will no longer see this page. ' : '') + 'The account keeps its keys, machines and models.',
      confirm: on ? 'Make administrator' : 'Remove administrator', danger: !on
    }).then(function(sure) {
      if (sure) send('admin', account, { admin: on ? 'true' : 'false' });
    });
  }

  function remove(account) {
    MR.confirm({
      title: 'Remove ' + account.email + '?',
      body: 'Its API keys stop working, so its machines disconnect and its clients are refused, and nobody can sign in to it. This cannot be undone.',
      confirm: 'Remove account', danger: true
    }).then(function(sure) {
      if (sure) send('remove', account);
    });
  }

  var rows = Array.prototype.slice.call(list.querySelectorAll('[data-account]'));
  rows.forEach(function(row) {
    var account = {
      id: row.getAttribute('data-account'),
      email: row.getAttribute('data-email'),
      admin: row.getAttribute('data-admin') === 'true',
      me: row.getAttribute('data-me') === 'true'
    };
    var slot = row.querySelector('[data-account-menu]');
    if (!slot) return;
    slot.appendChild(MR.kebab('Actions for ' + account.email, function() {
      var items = [
        { label: account.admin ? 'Remove administrator' : 'Make administrator', onClick: function() { setAdmin(account, !account.admin); } },
        { label: 'Set a password…', onClick: function() { setPassword(account); } },
        { label: 'Copy account ID', onClick: function() { MR.copy(account.id, 'Copied the account ID'); } }
      ];
      if (!account.me) {
        items.push({ sep: true });
        items.push({ label: 'Remove account…', danger: true, onClick: function() { remove(account); } });
      }
      return items;
    }));
  });

  // With enough accounts to lose one in, a box to find it by.
  var find = document.getElementById('accounts-find');
  if (find && rows.length >= 8) {
    find.hidden = false;
    find.addEventListener('input', function() {
      var want = find.value.trim().toLowerCase();
      rows.forEach(function(row) {
        row.hidden = !!want && (row.getAttribute('data-email') || '').toLowerCase().indexOf(want) < 0;
      });
    });
  }

  document.addEventListener('click', function(e) {
    var b = e.target.closest ? e.target.closest('[data-action="new-account"]') : null;
    if (b) { e.preventDefault(); newAccount(); }
  });
})();
