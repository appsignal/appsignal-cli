---
bump: patch
type: fix
---

Make `auth login` keep waiting for the real OAuth callback when other requests reach its local callback listener. Previously, any request to the listener, such as a browser preconnect, a request for another path, or a callback with the wrong state, could hang or end the login.