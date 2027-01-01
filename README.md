# Ladder AI Helper

Part of the ByteBoy family. A macOS menu-bar helper that lets AI agents see and operate
the apps you approve. Usable on its own through MCP; Dozer is one
client of it.

Status: early development.

## Build

    scripts/create-codesign-identity.sh        # once, in a real terminal
    CODESIGN_IDENTITY='ByteBoy Local Signing' scripts/build-app.sh

The signing key lives in its own locked keychain; each build asks for its
password. Anyone who can use that key can impersonate the helper.

Approvals last only while the asking connection is open.

## Install and connect an agent

    ditto "<target>/bundle/Ladder AI Helper.app" "/Applications/Ladder AI Helper.app"
    claude mcp add ladder -- "/Applications/Ladder AI Helper.app/Contents/MacOS/ladder" mcp

Any MCP client can run the same command over stdio. The first call starts the
app; grant it Accessibility and Screen Recording in System Settings.

## Host interface

A host app (Dozer) can show what agents do and control the helper over the same
socket, as the `Controller` role. The helper accepts that role only from a
process that is `com.byteboy.dozer`, signed with the helper's own certificate,
with the hardened runtime. A host should check the helper the same way before
launching it (`ladder_codesign::verify_at`), and send `hello` with
`ladder_proto::PROTOCOL_VERSION`: any other version is refused, and a host that
gets a different one back should not go on.

Requests, on top of the menu-bar ones (status, stop, resume):

- `subscribe` — status, the windows of approved apps and the activity log, then
  each change.
- `watch` / `unwatch` — live frames of one window of an app some connected agent
  may view (at most 10 a second, long edge 1600, only the newest kept).
- `show` — bring that app to the front so you can take over.
- `quit` — end the helper.

Events: `status`, `windows`, `activity`, `frame`, `no_frames`. After
`no_frames` with `minimized` the watch stays and frames resume when the window
is restored; after any other reason, `watch` again. A host cannot
approve anything; approval stays in the helper's own window. Frames and the
activity log are kept in memory only, and the log never holds typed text.

## Security

- Every app is approved by you, in the helper's window, per connection. Looking
  and operating are asked separately.
- Once you allow operating an app, what happens inside it (sending, deleting) is
  not asked again. An app with a built-in terminal can then run commands; Finder
  can move and delete files.
- Only the approved window is acted on. Menu bars are hidden, only a few
  shortcuts are allowed (none for the clipboard, quitting or closing).
- Nothing is typed, and no key pressed, in a window that has a password field,
  that cannot be checked for one, or while secure input is on anywhere.

## Known limits

- `computer_type` does not reach web content in Electron apps (seen in
  GeoGebra). Clicks and `computer_press_key` do, for letters, digits and named
  keys only.
- After some minutes without a look, the first action by position can be
  refused (`screenshot_context_missing`). The result carries a new screenshot;
  repeating the action works.
- A modal alert can be seen but not answered: its controls cannot be read,
  clicks by position are refused and so are keys. A person has to close it.
- `cmd+a` did not select all in a background TextEdit. Other shortcuts are run
  as menu items by title and can be refused in localized apps.
- A Paste button or right-click Paste inside an approved window is not blocked,
  so an agent that may operate an app can reach the clipboard that way.
- A password field that appears while a piece of text (up to 50 characters) is
  being sent is only noticed before the next piece.
- Terminals, password managers, System Settings, Dozer, Digger and the helper
  itself can never be viewed or operated.
- "Stop all" in the menu bar refuses everything until "resume".
- What an agent sees is sent wherever that agent sends it.

Opening the app yourself starts it too; it lives in the menu bar as "Ladder".
What was asked and answered is logged to
`~/Library/Application Support/Ladder AI Helper/logs/helper.log` (no
screenshots, window contents or titles).

Tools: `computer_list_windows`, `computer_open_app`, `computer_observe`,
`computer_click`, `computer_type`, `computer_press_key`, `computer_scroll`,
`computer_drag`.

See `docs/p1-acceptance.md` and `docs/p2-acceptance.md` for what was tested and
the known limits.
