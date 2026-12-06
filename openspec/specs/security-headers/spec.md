# security-headers Specification

## Purpose
TBD - created by archiving change document-existing-architecture. Update Purpose after archive.
## Requirements
### Requirement: Baseline security headers on every response

The `security_headers` middleware SHALL be layered on the application router and SHALL set the following headers on every response (HTML and otherwise):

- `X-Frame-Options: DENY`
- `X-Content-Type-Options: nosniff`
- `Referrer-Policy: strict-origin-when-cross-origin`
- `Content-Security-Policy: default-src 'self'; script-src 'self' 'nonce-<nonce>' 'strict-dynamic' https://js.stripe.com https://unpkg.com; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self' https://api.stripe.com; frame-src https://js.stripe.com; frame-ancestors 'none'; object-src 'none'; base-uri 'self'`

#### Scenario: Headers are set on every response

- **WHEN** any HTTP response leaves the application
- **THEN** the four baseline headers above SHALL be present, including on JSON, redirects, error responses, and static assets

### Requirement: CSP uses per-request script nonce, not 'unsafe-inline'

The Content-Security-Policy SHALL omit `'unsafe-inline'` from `script-src` and instead use a per-request nonce (24 random bytes, base64-encoded) plus `'strict-dynamic'`. Each request SHALL get a fresh nonce, drawn before the handler runs, stored as a request extension, and named in that response's policy header. Templates SHALL render it from their rendering context (`BaseContext::csp_nonce`, or a field of their own on a page that does not use the base layout) on every `<script>` they emit. The middleware SHALL NOT rewrite response bodies: text that merely spells a placeholder is data and is sent as stored. HTML fragments returned to htmx SHALL NOT contain `<script>` elements and SHALL declare behaviour with data attributes handled by `static/js/actions.js`. That script SHALL set `htmx.config.allowScriptTags = false`: htmx otherwise re-creates the script elements of swapped markup, and `'strict-dynamic'` runs a script created by a nonced one whatever nonce it carries, which would execute markup injected into a fragment.

#### Scenario: Inline script without matching nonce does not execute

- **WHEN** an attacker injects `<script>alert(1)</script>` into an HTML page
- **THEN** the browser SHALL refuse to execute the injected script because it carries no matching nonce

#### Scenario: Two requests get distinct nonces

- **WHEN** the same template is rendered twice for two different requests
- **THEN** the two responses SHALL carry distinct nonces in the CSP header AND in their `<script nonce="...">` attributes

#### Scenario: No response body is rewritten

- **WHEN** any response passes through the middleware
- **THEN** the body SHALL pass through untouched; only the headers SHALL be added

#### Scenario: Stored text spelling the old placeholder is shown as stored

- **WHEN** a page or an htmx fragment renders stored text containing `__CSP_NONCE__` (a member's name, say)
- **THEN** the text SHALL appear exactly as stored AND the response's nonce SHALL appear nowhere outside its `<script>` tags

#### Scenario: A script in swapped markup does not run

- **WHEN** htmx swaps in a fragment containing a `<script>` element, inline or with `src`, with or without a `nonce` attribute
- **THEN** the script SHALL NOT execute

#### Scenario: A page rendered outside a request gets no usable nonce

- **WHEN** a template is rendered where no request is being served (a test, a task spawned away from the request)
- **THEN** its `nonce` attributes SHALL be empty, which no policy matches

### Requirement: HSTS only when cookies are secure

The middleware SHALL emit `Strict-Transport-Security: max-age=31536000; includeSubDomains` ONLY when the configured cookies-are-secure flag is true. On dev/HTTP deployments, HSTS SHALL be omitted (browsers ignore HSTS over plain HTTP, but sending it would be noise).

#### Scenario: Dev deployment skips HSTS

- **WHEN** the application runs with `cookies_are_secure() = false`
- **THEN** responses SHALL NOT include the `Strict-Transport-Security` header

### Requirement: HTML rewrite is bounded in memory

The body-rewrite path SHALL cap the buffered body at 4 MB. Bodies larger than the cap SHALL be replaced with an empty body and the failure logged; mangled HTML SHALL never be returned.

#### Scenario: Oversized response is replaced with empty body, not corrupted

- **WHEN** a response body exceeds 4 MB during nonce-rewrite
- **THEN** the middleware SHALL log the error and return an empty body rather than partial/corrupted HTML

### Requirement: Session cookies use secure defaults

Authentication-related cookies (`session`) SHALL be set with `HttpOnly`, `Secure` (when `cookies_are_secure() = true`), and `SameSite=Lax` attributes. JavaScript SHALL NOT be able to read the session cookie via `document.cookie`.

#### Scenario: Session cookie carries HttpOnly + Secure + SameSite=Lax

- **WHEN** a successful login sets the session cookie on a TLS deployment
- **THEN** the `Set-Cookie` header SHALL include `HttpOnly`, `Secure`, and `SameSite=Lax`

#### Scenario: SameSite=Lax mitigates login CSRF

- **WHEN** an attacker hosts a cross-site form auto-submitting a login POST
- **THEN** the browser SHALL NOT include the victim's session cookie due to `SameSite=Lax`, mitigating login-CSRF in concert with the explicit Origin/Referer checks on `/auth/login`

