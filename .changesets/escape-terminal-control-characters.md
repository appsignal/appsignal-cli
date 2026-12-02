---
bump: patch
type: security
---

Escape terminal control characters in human-readable output. Log lines, incident details, error messages and other data from AppSignal could contain escape sequences that rewrite the terminal screen, change the window title, or hide text. These characters are now shown as visible escapes like `\x1b`. JSON output is unchanged.