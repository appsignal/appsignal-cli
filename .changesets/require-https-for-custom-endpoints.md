---
bump: patch
type: security
---

Require `https://` for custom `endpoint` and `rest_endpoint` values, and for OAuth endpoints advertised by the server, so OAuth codes and tokens are never sent in cleartext. Plain `http://` is still accepted for `localhost`, `*.localhost`, `127.0.0.1` and `::1`, for local development.