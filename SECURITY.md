# Security policy

## Supported versions

Security fixes go into the latest release. Previews (`*-preview.*`) are superseded by the next preview or release and receive no separate fixes. Upgrade to the latest release before you report a problem.

## Reporting a vulnerability

Report vulnerabilities privately through GitHub: open the repository's **Security** tab and choose **Report a vulnerability**. Do not open a public issue, pull request, or discussion for a suspected vulnerability.

Include the version or image digest, the configuration that matters (for example the reverse proxy, `TRUSTED_PROXIES`, and enabled outbound features), and the steps to reproduce. Omit tokens, passwords, full destination URLs, backups, and personal visitor data. Use synthetic data in a reproduction.

Fixes are released as a new version, and the advisory is published when the fix is available.

## Scope

In scope are the ShortCircuit application, its container image, the Unraid template, and the release workflow in this repository. The deployment guidance in [Unraid installation](docs/UNRAID_INSTALLATION.md) and [Nginx Proxy Manager](docs/REVERSE_PROXY.md) describes the configuration the security model assumes. See the [security design](docs/SECURITY.md) and the [threat model](docs/THREAT_MODEL.md) for the controls, trust boundaries, and accepted residual risks.
