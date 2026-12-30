# What the driver returns for operating tools

Measured 2026-12-30 with the signed app against TextEdit (macOS 27.3.1,
`cua` rev `abd063b`). The front app and the mouse pointer did not change.

- `element_token` (`s00000001:1`) from `get_window_state` works in later calls
  with the same `session`. A newer snapshot makes it `stale_element_token`.
- `structuredContent.effect`: `confirmed`, `unverifiable`, or `refused`
  (with `is_error`, `status: "refused"`, and an `error_code`). Refusals seen:
  `stale_element_token`, `screenshot_context_missing`, `menu_path_unavailable`.
- Token click, typing and Return came back `confirmed`; scroll, drag and pixel
  click came back `unverifiable`.
- Action results carry no image; take a new one.
- Click coordinates are screenshot pixels (same space as `screenshot_width`).
- The tree has the app's menu bar as a top-level `AXMenuBar` with its items.
  A multi-line value continues on unindented lines, so row text is untrusted.
- A command shortcut is run by pressing the matching menu item, found by
  title. `cmd+z` was refused in a Chinese TextEdit: the driver looked for
  "撤销" and the item is "撤销键入". Nothing was done.
