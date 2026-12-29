---
name: mockup
description: How to change and verify `docs/mockups/index.html`, unidb's interactive UI spec. Serving it, driving it with playwright-cli, the screenshots a change needs, and cleaning up. Use for any change to the mockup, when asked to show a feature in the mockup, or to screenshot or review it.
---

# Mockup

`docs/mockups/index.html` is one self-contained file: tokens and CSS at the top, then the screens
(`SCREENS`, grouped by `GROUPS` in the bar) and event handlers. It is the UI spec the app follows,
so a rule changed here is changed in `docs/plan.md` and `docs/features.md` in the same batch.

Load `ui-rules` before changing it.

## Change

- Reuse the tokens and classes that are there. New CSS goes next to the rules it relates to.
- Every interaction the change adds works: clicks, the context menu, the palette entry, keyboard.
- Text is real product copy, never a description of the mockup.
- Example data agrees with itself: rows match the filter above them, totals match the rows.

## Verify

```bash
just mockup 8771 >/dev/null 2>&1 & echo $! > "$SCRATCH/srv.pid"
playwright-cli -s=mockup open http://127.0.0.1:8771/index.html
playwright-cli -s=mockup resize 1440 900
```

1. Drive every state the change touches and look at every screenshot.
2. Check dark and light, and a narrow window when layout changed.
3. `playwright-cli -s=mockup console error` shows zero errors after the whole run.
4. Check the `ui-rules` list against the screenshots.

## Clean up

Close the browser session, kill the server by its saved PID (never `pkill -f`), and delete the
screenshots and any `.playwright-cli/` directory the run created.
