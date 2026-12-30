# P1 acceptance (2026-12-30, macOS 27.3.1)

Signed with a self-signed identity (`ByteBoy Local Signing`, separate locked
keychain), installed in `/Applications`, driven through `ladder mcp` by a
scripted MCP client. TextEdit was the target.

## Passed

| Check | Result |
|---|---|
| First start through MCP, no permissions | app opens itself; `PermissionMissing`, no image |
| After granting both permissions (fresh install) | screenshot and accessibility tree of the approved window only |
| Second call, same connection | no new question, 0.3 s |
| New connection | asks again |
| Deny | no image; repeat call refused without a window |
| Forbidden app (Dozer window id given directly) | `Forbidden`, no window; absent from the window list |
| Menu "stop all" | list and observe return `Stopped`, also after the helper is restarted; "resume" lifts it |
| Rebuild and reinstall | permissions kept, screenshot without re-granting |
| Locked screen | `ScreenLocked`; works again after unlocking |
| Screen Recording revoked while running | `Driver` error saying to quit and reopen (see below) |
| ...after restarting the helper | `PermissionMissing` |

A real agent (`claude -p`, only the two Ladder tools) listed windows, asked
for TextEdit, was approved in the window and read the document. The
accessibility tree also carried the app's top-level menu bar titles (not menu
contents).

Opening the app (as a double click does) keeps it running in the menu bar. The
log recorded the request, the question, the click and its source, and the
result, without window titles or contents.

## Synthetic clicks on the approval window

A real mouse click is accepted. Ignored: accessibility press, background
coordinate click (the driver routes it through accessibility), foreground
synthetic mouse click. **Not tested:** an event forged with source pid 0,
which needs a process allowed to post events.

## Known limits

- Revocation is not seen by the running process (macOS caches the answer), so it
  is reported as a failed capture, not `PermissionMissing`, until a restart.
- The real-agent run had Dozer running (the helper does not use it).
- Not tested: the Controller role (needs a host signed with the same identity),
  the five-minute timeout on the signed build.
- Cancelling one MCP call drops the connection and with it its approvals.
- A hostile caller can ask again by reconnecting.
- Menu items (including "resume") do not reject synthetic clicks.
- This-connection approvals cannot be listed or revoked in the menu; "stop all"
  is the only way to cut them off.
- Missing permissions trigger the system prompt on each `observe`.
- Approval buttons accept a mouse click only (no keyboard or VoiceOver).
- The forbidden list does not cover every terminal or password manager.
