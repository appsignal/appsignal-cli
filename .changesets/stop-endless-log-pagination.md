---
bump: patch
type: fix
---

Stop `logs search --page-all` from requesting the same page forever when more than 100 log lines share one timestamp. The search now stops with a warning that results may be incomplete.