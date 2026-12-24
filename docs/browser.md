# Browser control

An agent in a Limux terminal can open a page in the built-in browser, read it, click and type in it, and take screenshots. You see the same page and can use it at the same time.

```bash
# Open a page next to the terminal. The answer holds its surface_ref.
tab=$(limux --json browser open http://localhost:3000 | jq -r .surface_ref)

limux browser "$tab" snapshot --interactive
# - document "Sign in"
#   - textbox "Email" [ref=e1]
#   - textbox "Password" [ref=e2]
#   - button "Sign in" [ref=e3]

limux browser "$tab" fill @e1 ada@example.com
limux browser "$tab" fill @e2 "$PASSWORD"
limux browser "$tab" click @e3
limux browser "$tab" wait --url /dashboard
limux browser "$tab" screenshot --out dashboard.png
```

`limux --help` lists every subcommand. Add `--json` for the full answer.

## Elements

Name an element by a CSS selector, or by a reference such as `@e3` from `snapshot` or `find`. A reference stays valid until its element leaves the page, and is never used again for another one, in any tab. `find` looks for elements by what they are:

```bash
limux browser "$tab" find role button --name "Sign in"
limux browser "$tab" find label Email
limux browser "$tab" find text "Forgot password" --exact
```

Selectors, snapshots and `find` also reach into open shadow roots and into frames of the same site.

An option comes with two dashes, so put `--` before text that starts with them: `limux browser "$tab" fill @e1 -- --help`.

A click fails if something else covers the element, such as a dialog, and names what is in the way.

## Waiting

A command waits up to 10 seconds for a page that is still loading. A click does not wait for what it sets off, so follow it with `wait`:

```bash
limux browser "$tab" wait "#results"                       # visible
limux browser "$tab" wait --text "Saved"
limux browser "$tab" wait --function "window.jobs === 0" --timeout-ms 60000
```

The limit is 10 seconds unless you set `--timeout-ms`, up to 4 minutes.

## Scripts

`eval` runs a script in the page and prints its value. It waits for a promise if the script is a single expression.

```bash
limux browser "$tab" eval "document.title"
limux browser "$tab" eval "fetch('/api/health').then(r => r.status)"
```

A script that never ends keeps the page busy, and other commands for that tab time out. `goto` then stops the page and opens the new one, after a few seconds.

## Console

`console` prints what the page wrote to its console, and `errors` its uncaught errors and files that failed to load. Limux keeps the latest 500 of each, across pages, until `console clear`.

```bash
limux browser "$tab" errors
# [error] TypeError: undefined is not an object (http://localhost:3000/app.js:12:5)
```

Recording starts when a `limux browser` command first uses the tab. For a tab you opened yourself, reload the page to see its earlier messages.

## Limits

- Clicks and keys are events created by a script. Pages can tell them from real ones, `:hover` styles do not apply, and they cannot open a file picker or a new window.
- A page that shows an alert or a question stops until someone answers it in the Limux window. The command that met it reports its text.
- Frames from another site are not readable.
- The browser keeps your sign-ins, and any program that can reach the Limux control socket can use pages as you. Web pages can also contain text meant to mislead an agent.
- A snapshot shows passwords as dots, but `get value` returns them.
- Commands for cookies, downloads, frames and the network are not available in the app yet.
