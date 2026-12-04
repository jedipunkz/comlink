# Security Policy

## Reporting a vulnerability

Please report vulnerabilities privately through GitHub: **Security → Report a vulnerability** on this repository. Do not open a public issue.

Include the affected version or commit, a description, and steps to reproduce.

## Scope

- `comlink-agent` (daemon and bridge), `comlink-core`, `comlink-cli`, and the Android app once released.
- The security model is described in [DESIGN.md](DESIGN.md) §7: authentication and transport security come from SSH; the agent has no network listener and accepts only same-UID peers on its Unix socket.

## Dependency monitoring

- `cargo deny check` (advisories, licenses, sources) runs on every push, every pull request and daily (`.github/workflows/security.yml`).
- Dependabot proposes dependency and GitHub Actions updates weekly.
- GitHub Actions are pinned to commit SHAs.
