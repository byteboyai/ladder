# Ladder AI Helper

Part of the ByteBoy family. A macOS menu-bar helper that lets AI agents see (and,
later, operate) the apps you approve. Usable on its own through MCP; Dozer is one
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

## Security

- Every app is approved by you, in the helper's window, per connection.
- Terminals, password managers, System Settings, Dozer, Digger and the helper
  itself can never be viewed.
- "Stop all" in the menu bar refuses everything until "resume".
- What an agent sees is sent wherever that agent sends it.

Opening the app yourself starts it too; it lives in the menu bar as "Ladder".
What was asked and answered is logged to
`~/Library/Application Support/Ladder AI Helper/logs/helper.log` (no
screenshots, window contents or titles).

See `docs/p1-acceptance.md` for what was tested and the known limits.
