# P2 acceptance, 2026-12-30

Run on one Mac against the self-signed build, driven over `ladder mcp`.

## Passed

| Check | Notes |
|---|---|
| View and operate asked separately | |
| Approval click leaves the front app in place | after `ead2a45` |
| Actions leave the front app and the mouse in place | |
| TextEdit: click, typing Chinese and newlines, `cmd+z`, scroll, drag | |
| Refused: `cmd+v`, tab in text, forbidden app (Terminal) | |
| Password window: typing and keys refused | test app with a secure field |
| Electron (GeoGebra): look, click by position, single keys | |
| iOS simulator in Device Hub: start, tap, swipe | |
| "全部停止" during repeated actions | stopped at the next action, said that input had already been sent |

## Found and fixed during acceptance

| Found | Fix | Seen working on this Mac |
|---|---|---|
| The approval panel took the front | `ead2a45` | yes |
| A click that opened a modal reported `refused` | new window means `unverified` | not yet |
| A modal alert could not be observed (`ax_window_unresolved`) | screenshot returned without controls | not yet |

## Known limits

See "Known limits" in the README: typing into Electron web content, `cmd+a`,
the first action by position after a pause, in-window Paste, password fields
that appear mid-piece.

## Not run

- `claude -p` end to end with the P2 tools
- menu rows absent from the list, checked by eye on a real app
- two agents contending for one window (unit tests only)
- browser login page, save dialog
