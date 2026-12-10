---
bump: patch
type: security
---

Store OAuth credentials in files only your user can read. Config files were previously written with the default file permissions, which usually made them readable by other users on the same machine, and overwriting a file did not tighten its permissions. Config files are now created with mode `0600` before any data is written, and existing config files with tokens are made private when read.

Project-specific OAuth tokens are no longer stored in the project's `.appsignal.toml`. They are stored in `~/.config/appsignal/credentials/` instead, and tokens in an existing `.appsignal.toml` are moved there automatically. If a `.appsignal.toml` with tokens was ever committed or shared, revoke those tokens on the OAuth Tokens page of your AppSignal account settings and run `appsignal-cli auth login` again.