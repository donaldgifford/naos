# Security

## Reporting Vulnerabilities

Report a vulnerability through GitHub's
[private vulnerability reporting](https://github.com/donaldgifford/naos/security/advisories/new).
Do not open a public issue, pull request or discussion for it.

Only the current `main` branch receives fixes.

naos does not sandbox the VMM process yet (see ADR-0010). Do not use it to run
untrusted guests.

## Supply-Chain Controls

Dependencies are checked by `cargo deny` (advisories, licences, sources) on
every pull request and by a weekly `cargo audit` run. Run the same check locally
with `just deny`.

Renovate proposes dependency and tool updates; tools are pinned in `mise.toml`
and installed with `mise install`.
