# Security policy

Report security issues privately through the repository's
[Security Advisories](https://github.com/Arlangue/RustyNeko/security/advisories)
page when **Report a vulnerability** is available. If it is unavailable, open a
[GitHub issue](https://github.com/Arlangue/RustyNeko/issues/new) asking the
maintainer for a private reporting channel. Keep technical details, credentials,
and personal data out of public issues.

A private report should include the affected version or commit, operating
system, interface (desktop, CLI, or headless), and the impact.

The headless API allows operations such as editing bookmarks and starting
update checks. Keep it on loopback or behind an authenticated reverse proxy
with TLS, and set `RUSTYNEKO_AUTH_TOKEN` (or `RUSTYNEKO_AUTH_TOKEN_FILE`) before
exposing it. The server only accepts loopback `Host` values by default; add a
reverse-proxy hostname with `RUSTYNEKO_ALLOWED_HOSTS`. See the
[Docker deployment guide](docs/DOCKER.md).
