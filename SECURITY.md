# Security Policy

## Reporting a vulnerability

Please do not report security vulnerabilities in public issues, pull requests or discussions.

Report them privately through GitHub:

1. Open the [Security tab](https://github.com/HeliosSoftware/hfs/security) of this repository.
2. Choose **Report a vulnerability**.

Or go straight to the [report form](https://github.com/HeliosSoftware/hfs/security/advisories/new). The report is visible only to you and the maintainers.

A useful report includes:

- the affected version, and which binary or crate (`hfs`, `hts`, `helios-rest`, ...);
- the configuration that matters: storage backend, whether authentication is enabled, any relevant `HFS_*` or `HTS_*` settings;
- steps to reproduce, or a request that shows the problem;
- what an attacker gains.

## What to expect

- We acknowledge a report within three working days.
- We tell you whether we can reproduce it, and keep you informed while we work on a fix.
- We publish the advisory once a release carries the fix, and credit you unless you ask us not to.

Please give us the chance to release a fix before you disclose the problem publicly.

## Supported versions

Security fixes go into the latest release only. Older releases do not receive backports; the fix for a vulnerability in an older release is to upgrade.

## Where fixes are announced

- [GitHub security advisories](https://github.com/HeliosSoftware/hfs/security/advisories) for this repository. Each one names the affected versions, the conditions under which a deployment is exposed, and the fixed version.
- A Security section at the top of the [release notes](https://github.com/HeliosSoftware/hfs/releases) of the release that carries the fix.
