# Security Policy

## Supported versions

Security fixes are provided for the latest release line (`0.1.x`) and the `main` branch.

| Version | Supported |
|---|---|
| `0.1.x` (latest release) | Yes |
| Older releases | No |

## Reporting a vulnerability

Please do not open a public GitHub issue for security vulnerabilities.

Report vulnerabilities privately using GitHub Security Advisories:

- https://github.com/Wagustin/gworkspace-mcp/security/advisories/new

Include as much of the following information as possible so the report can be reproduced and evaluated quickly:

- A description of the issue and the affected component or tool
- Steps to reproduce or a minimal proof of concept
- Affected version or commit, OS, and MCP client (if relevant)
- Potential impact and any suggested remediation

## Response expectations

- **Acknowledgment:** You can expect an initial response acknowledging receipt within 3 business days.
- **Triage and updates:** Once confirmed, we will provide status updates as we investigate and prepare a fix.
- **Disclosure:** Please allow reasonable time to release a patch and publish an advisory before disclosing details publicly. Credit will be given in the advisory if desired.

For details on the server's threat model, path guards, token handling, and HTTP retry policy, see [docs/SECURITY-MODEL.md](docs/SECURITY-MODEL.md).
