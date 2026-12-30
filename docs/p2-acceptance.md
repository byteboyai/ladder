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
| Stop stays in force after the helper restarts | until "继续" |
| `claude -p` end to end | listed windows, looked, clicked, typed a line into TextEdit, looked again; the text was there |

## Found and fixed during acceptance

| Found | Fix | Seen working on this Mac |
|---|---|---|
| The approval panel took the front | `ead2a45` | yes |
| A click that opened a modal reported `refused` | new window means `unverified` | yes |
| A modal alert could not be observed (`ax_window_unresolved`) | screenshot returned without controls | yes |
| Another run of the same click reported `refused` and "the window is gone" while the alert opened | a vanished window also means `unverified` | not yet, unit test only |

## Known limits

See "Known limits" in the README: typing into Electron web content, `cmd+a`,
the first action by position after a pause, in-window Paste, password fields
that appear mid-piece.

A modal alert whose controls cannot be read is view-only: clicks by position
are refused by the driver (`background_unavailable`), and keys are refused
because the window cannot be checked for a password field.

## Not run

- menu rows absent from the list, checked by eye on a real app
- two agents contending for one window (unit tests only)
- browser login page, save dialog
