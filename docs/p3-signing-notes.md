# Can a CEF host pass the Controller check? (2026-12-30)

The check wants the identifier, the helper's own certificate and the hardened
runtime. Tried by re-signing copies of an installed Dozer with a self-signed
certificate (no Team ID).

| Signing | Result |
|---|---|
| hardened runtime only | starts; the CEF framework is rejected: library validation, "different Team IDs" |
| plus `disable-library-validation` on the app and every CEF helper | starts; pages stay blank, renderers crash (`V8 process OOM`) |
| plus `allow-jit` on the base `Dozer CEF Helper.app` | works |

Renderers are launched from the base helper, so it needs `allow-jit`, not only
the "(Renderer)" one. The ad-hoc release build never enabled the hardened
runtime, which is why its script did not show this.

The working copy satisfies the helper's requirement as a running process
(identifier and leaf certificate, flags `runtime`).

`disable-library-validation` lets the host load libraries signed by anyone, so a
program that can rewrite the host's bundle could act as the Controller: see
approved windows, stop and resume. It still could not approve anything.

Not tried: a certificate with a Team ID (Apple Development or Developer ID),
which may keep library validation on.
