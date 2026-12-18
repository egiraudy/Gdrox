# Security policy

Gdrox syncs people's real files with Google Drive, so a security problem can mean lost or exposed data. Thank you for reporting one privately.

## Reporting a vulnerability

**Do not open a public issue, PR or discussion for a vulnerability.**

Use GitHub's private reporting: go to the [Security tab](https://github.com/egiraudy/Gdrox/security) and choose **Report a vulnerability**, or open [the report form](https://github.com/egiraudy/Gdrox/security/advisories/new) directly. Only the maintainer can read it.

Please include:
- the Gdrox version (or commit) and macOS version;
- what you found, the steps to reproduce it (a simulator test in `crates/gdrox-sim/tests` is ideal), and its impact;
- any suggested fix.

**Never include real credentials, OAuth tokens, refresh tokens or upload session URLs**, and do not test against someone else's Google account. If a secret has leaked, say where, and revoke it first.

## What is in scope

Anything that could lose, corrupt or expose user data, including:
- a break of the three safety invariants in [`AGENTS.md`](AGENTS.md): Gdrox calling Drive's `files.delete` or `emptyTrash`, unlinking user data outside `LocalFs::purge` without a `PurgePermit`, or deleting when it should have paused or merged;
- a way around the Safety Gate or Holding area;
- leaked or mishandled OAuth tokens, Keychain items or upload session URLs;
- unsafe handling of the local state database, the agent's IPC socket, or the updater (for example an unsigned or tampered update being accepted);
- a vulnerable dependency that Gdrox's use actually reaches.

Out of scope: problems that need an attacker who already controls the user's Mac account or Google account, and bugs with no security impact (open a normal issue for those).

## What to expect

This is a small project, so these are goals, not guarantees:
- an acknowledgement within **7 days**;
- an assessment and a plan within **14 days**;
- a fix released as soon as it is ready and tested, with the report kept private until then.

Fixes are announced in the release notes and [`CHANGELOG.md`](CHANGELOG.md), and credited to the reporter if they wish. We ask for coordinated disclosure: please give us a reasonable time to ship a fix before publishing details.

## Supported versions

Gdrox is pre-1.0. Only the **latest release** (and `main`) receives security fixes.
