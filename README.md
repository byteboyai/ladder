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
