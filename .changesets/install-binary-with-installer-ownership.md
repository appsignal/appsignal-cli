---
bump: patch
type: security
---

Install the `appsignal-cli` binary owned by the user running the installer, with mode `0755`. Previously, running the install script with `sudo` restored the user and group IDs recorded in the release archive, which could leave the installed binary writable by a local user with a matching ID. The installer now rejects archives that contain anything other than the `appsignal-cli` executable, and release archives no longer record the build machine's user IDs.

If you installed with `sudo sh` before this release, reinstall, or run `sudo chown root: /usr/local/bin/appsignal-cli && sudo chmod 0755 /usr/local/bin/appsignal-cli`.