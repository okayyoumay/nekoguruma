---
applyTo: "web/**"
---

# Review guidelines: the browser UI

The UI in `web/` is TypeScript with Lit (design 9.6, ADR-566). The server serves it under a
strict Content Security Policy: scripts and styles from its own origin only, no inline script or
style, no `eval`, and connections only to its own origin and to `http://127.0.0.1` for the
agent's on-site approval listener (ADR-582).

Flag as P0:

- **Script injection (XSS)**: text that comes from the server, the URL or the user put into the
  page as markup: `unsafeHTML`, `unsafeSVG`, `innerHTML`, `outerHTML`, `insertAdjacentHTML`,
  `document.write`, a string built into markup and parsed, or such text in an `href`, `src` or
  `action` without a scheme check (`javascript:`). Operators, agents and vehicles all supply
  text the page shows, so treat every value read from the Web API as untrusted, including
  annotations, document names and decoded vehicle values.

Flag as P1:

- **Content Security Policy**: a `style` attribute or `<style>` element in a template, an inline
  event handler attribute, `eval`, `new Function` or a string passed to `setTimeout`, a script,
  font or image from another origin, or a connection to an origin the policy does not allow.
  A change that would need the policy widened is a design change (design 9.6), not a UI fix.
  Lit's `static styles` are fine: they load as constructed style sheets.
- **Session handling**: a session cookie, approval token or other credential stored in
  `localStorage`, `sessionStorage`, a URL or a log; a request that leaves out the credentials
  mode or the shared request helpers in `api.ts`, so that a 401 no longer signs the user out; a
  timer or repeated request that keeps an unattended screen's session alive (design 9.6,
  ADR-469).
- **A destructive action without its server rule**: a button that deletes, cancels or approves
  where the server's route does not exist or does not judge the same role, as if hiding the
  button were the access check.

Flag as Medium:

- Code that relies on a browser feature newer than Baseline Widely available without saying so
  and without a fallback (design 9.6).
