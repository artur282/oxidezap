# Security Policy

## Supported versions

| Version | Supported |
| --- | --- |
| `main` (latest commit) | Yes |
| Latest tagged release | Yes |
| Older releases | No |

## Reporting a vulnerability

Please do not report security vulnerabilities in public issues, discussions, or
pull requests.

Use GitHub private vulnerability reporting:

https://github.com/artur282/oxidezap/security/advisories/new

Include:

- A description of the issue and the affected version or commit.
- Reproduction steps or a proof of concept.
- The impact you believe it has.
- Any suggested fix or mitigation.

If private reporting is unavailable, open a public issue that only asks for a
private contact channel. Do not include exploit details in that issue.

## Scope

In scope:

- WhatsApp Web session and credential handling, including account isolation.
- The application lock and settings import/export paths.
- Download handling, URL argument handling, and the `whatsapp://` handler.
- The boundary between the GPUI shell and the WebKitGTK view.
- Proxy configuration and any place where user-controlled data reaches a
  privileged operation.

Out of scope:

- Vulnerabilities in WhatsApp Web, WebKitGTK, GPUI, or other dependencies that
  are already fixed upstream. Report those upstream; this project will update.
- Attacks that require a compromised local account, physical access, or an
  already-root shell, unless the application is supposed to cross that
  privilege boundary.
- Social engineering, spam, and denial-of-service against GitHub.

## Release and update integrity

Release artifacts and the release `SHA256SUMS` file are published from GitHub
Actions. `SHA256SUMS` is signed with a minisign key whose public key is
embedded in the application; the updater verifies that signature before it
trusts any checksum. The private key lives only in a protected GitHub Actions
secret and is never committed. A missing, unsigned, or invalid signature fails
closed and leaves the installed executable untouched.

## Known dependency advisories

`cargo audit` is part of CI and blocks releases on new vulnerabilities. The
remaining RustSec warnings are informational and documented here:

- `glib` `VariantStrIter` unsoundness (RUSTSEC-2024-0429, Dependabot alert #1,
  issue #59): OxideZap never calls `Variant::array_iter_str` or
  `VariantStrIter` iterators, and no dependency in the resolved tree uses
  them. The gtk3-rs 0.18 stack pins `glib` 0.18 until a gtk4/webkit6
  migration; the affected functions are unreachable from this codebase.
- Unmaintained transitive crates (RustSec informational warnings): `chrono`,
  `paste`, `proc-macro-error`, `rustybuzz`, `ttf-parser`, `zbus_names`,
  `zvariant`, and `zvariant_derive`. They are pulled in by GPUI/GTK and
  tooling; no fixed releases exist yet.

## Response

This is a personal open-source project maintained on a best-effort basis. We aim
to acknowledge reports within 7 days and to publish a fix or mitigation as soon
as practical. We will credit reporters in the advisory unless you ask us not to.

## Safe harbor

We will not pursue legal action for good-faith security research that follows
this policy, stays within the scope above, and avoids privacy violations, data
destruction, and service disruption.
