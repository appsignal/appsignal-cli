---
bump: patch
type: fix
---

Time out AppSignal API and OAuth requests that hang. Requests now fail after 10 seconds when no connection can be made, and after 60 seconds in total, instead of waiting forever when a server or network stops responding.