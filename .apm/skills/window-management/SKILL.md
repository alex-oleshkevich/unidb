---
name: window-management
description: How unidb opens OS windows with GPUI and what the window manager (niri) is told about them - WindowKind, the parent rule, dialogs, app_id, decorations, placement. Use when opening or changing a window, choosing Normal, Floating or Dialog, or when a window tiles, floats, stacks or raises wrongly.
---

# Window management

The window manager knows only what the window's `WindowKind` and parent tell it. A confirmation, a
picker or a popover is drawn inside a window and the compositor never sees it.

| Window | Count | Kind |
| --- | --- | --- |
| Project | one per project | `Normal` |
| Settings | one per app | `Floating` on Linux, `Normal` elsewhere |

Both start from `rever_ui::window_options(app_id, title, cx)`. Keep the `app_id`: on Wayland GPUI
raises a window through xdg-activation only when it has one.

## What each kind tells Wayland

| Kind | niri |
| --- | --- |
| `Normal` | plain toplevel, tiled as a column |
| `Floating` | `set_parent`: floats over the parent. On macOS it stays above every app, so use `Normal` there |
| `Dialog` | `set_parent` and `set_modal`: input to the parent is blocked. Prefer an in-window dialog |
| `AnchoredPopup` | `xdg_popup` on the named parent, for a menu that leaves the window |

## The parent rule

GPUI picks the parent when the window opens: on Wayland, the window holding keyboard focus. Open a
`Floating` or `Dialog` window from a handler that runs in its parent, never from a background task
that finishes after focus moved.

## Placement and controls

- The compositor places new windows; never move one to fight it.
- Draw window controls only where `window.window_decorations()` is client-side.
- Linux is Wayland only: no X11 checks.

Every kind change is checked live per the `live-run` skill.
