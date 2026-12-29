---
name: ui-rules
description: The user's standing rules for unidb's interface, which win over any generic design advice. Use before designing, changing or reviewing any screen, panel, dialog, popover, setting, label, empty state or piece of interface copy, in the mockup or in the GPUI app.
---

# UI rules

The user set these; they override `gpui-kit-design-guides`, `impeccable` and any other design skill
where they disagree. The design context is `.impeccable.md`, and `docs/mockups/index.html` shows
every rule applied.

## A desktop app

- Close to Zed: default cursor, chrome text not selectable, right-click menus, popovers anchored to
  their trigger, window controls drawn only where the desktop doesn't draw them.
- A right-click menu on every row, tab, cell and editor that has an action, also on Shift+F10; an
  action that cannot run is disabled, not hidden.
- Every split between panes can be dragged; tabs and result columns are reordered by dragging.
- Every control is a Tab stop with a visible focus ring, scrolled into view when it takes focus,
  and activated by Enter or Space.
- Text wraps inside its own column at 800x600; nothing runs past a pane edge.
- One filled button per view; everything else is outlined or plain.

## Content

- The rows and the SQL are the loudest things on screen.
- **Labels only where the user asked for them or where they carry information.** No eyebrows, no
  section notes, no marketing copy, no text that explains the interface. Helper text only as the
  one-line muted description under a setting.
- A production connection and read-only mode are always visible.
- NULL, an empty string and a truncated value look different from each other.
- An error shows the server's own text and the place in the SQL.
- No backend leakage (crate names, internal ids), no fake telemetry, no static badges ("synced",
  "connected"), no gradients, no cards, no emoji, no toasts, no dimmed modal backdrops.
- Never offer a raw settings file.

## Look

- Inter at 14px for chrome, JetBrains Mono at 13px only for code and cell values.
- 34px title bar, 32px tab strip and panel headers, 30px status bar, 26px tree rows, 24px grid and
  menu rows, 28px buttons and inputs. Palette: 544px wide, 36px input, 32px rows.
- Zed's surface steps: the editor is the darkest surface (lightest in the light theme), panels,
  tab strip, menus and popovers one step up, title and status bars one more.
- WCAG AA in both themes: text ≥4.5:1 on every surface, input borders ≥3:1.
- Neutrals plus one blue accent.

## Review

Check every rule above against the screenshot, and say which rule a deliberate exception breaks
and why.
