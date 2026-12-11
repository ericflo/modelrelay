# Dashboard and site checks

A local stack to look at the dashboard and the public site in, and scripts that drive a browser through it: screenshots at desktop and phone sizes, behaviour checks, and audits of layout, contrast and page structure.

Nothing here runs in CI. Run it by hand after changing a template in `crates/modelrelay-web` or a page in `crates/modelrelay-cloud`.

## Requirements

- Docker, for Postgres
- Node 18 or later, and `playwright-core`:

  ```bash
  cd scripts/ux && npm install playwright-core
  ```

- Chromium or Chrome. The scripts use the one installed on the machine. To use another, set `CHROMIUM` to its path, or let Playwright download one with `npx playwright-core install chromium`.

## The stack

```bash
scripts/ux/stack.sh up        # build, start everything, make an account and a key
scripts/ux/stack.sh status
scripts/ux/stack.sh down      # stop everything and remove the database
```

`up` starts:

| What | Where |
|------|-------|
| Postgres, in a container named `modelrelay-uxdev-pg` | `127.0.0.1:55432` |
| The relay | `http://127.0.0.1:18080` |
| The dashboard, as a self-hosted install | `http://127.0.0.1:18081` |
| The same dashboard with no public addresses set, as the hosted site runs | `http://localhost:18082` |
| A fake model server | `127.0.0.1:18090` |
| Three workers: `tower-4090`, `mac-studio`, `rack-a6000` | |

It then makes one account (the email and password are in `lib.js`), gives it an API key, connects the workers with that key, and sends a little traffic so the figures are not all zeros.

Everything listens on `127.0.0.1` only. The passwords and secrets in `stack.sh` and `lib.js` are throwaways that exist only in this stack. `MODELRELAY_API_KEY` is unset for every process the stack starts, so a real key in your shell never reaches it.

The stack runs the binaries in `target/debug` (or `$CARGO_TARGET_DIR/debug`). After changing a template:

```bash
cargo build -p modelrelay-cloud
scripts/ux/stack.sh restart dash
scripts/ux/stack.sh restart hosted
```

The stack's relay has no GPU cloud keys, so it has no virtual models, rentals or spend of its own. `mocks.js` answers those endpoints in the browser with a populated account (`'full'`) or a new one (`'empty'`), and every script below uses it.

## Screenshots

```bash
node scripts/ux/capture.js r1                        # the dashboard, desktop and phone, dark
node scripts/ux/capture.js r1 --light --pub          # both themes, and the public pages
node scripts/ux/capture.js r1 mobile-dark/dash-spend # only the shots whose name contains this
```

Shots are written to `scripts/ux/shots/<label>/<viewport>-<theme>/`. On a phone a page is captured one screenful at a time (`dash-spend-1.png`, `dash-spend-2.png`, …), since a whole page is too tall to read.

## Checks

Each exits 1 if it finds something, apart from `touch.js`.

| Script | What it checks |
|--------|----------------|
| `check.js` | How the dashboard behaves: navigation and addresses, forms and their errors, menus, dialogs, the keyboard, a relay that is down |
| `overflow.js` | Every page at twelve widths from 320px to 1280px: nothing makes the page scroll sideways |
| `dialogs.js` | Every dialog at four phone widths: nothing sticks out of it |
| `contrast.js` | Text contrast against WCAG AA on every page, in both themes |
| `contrast-states.js` | The same for an empty account, a relay that is down, open menus, form errors, tooltips and the phone's More sheet |
| `basics.js` | Every page has a language, a title and a description of its own, one `h1`, headings in order, a name on every link, button and input, and alt text |
| `touch.js` | A report of things to tap on a phone that are under 32px. Marks in a chart and a few inline links are small on purpose |

```bash
cd scripts/ux
for check in check overflow dialogs contrast contrast-states basics; do
  node $check.js | tail -3
done
```

`scripts/ux/run/` (the stack's logs, process ids, session and key) and `scripts/ux/shots/` are ignored by git.
