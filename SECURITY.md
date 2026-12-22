# Security

## Report a vulnerability

Report it privately through [GitHub security advisories](https://github.com/jest-cloud/cradle/security/advisories/new). Please don't open a public issue. Include the Cradle version, what an attacker needs, what they gain and steps to reproduce it. Remove real credentials and project data.

Fixes ship in a new release. Only the latest release is supported.

## What Cradle protects

Cradle separates branches that trust each other. It is **not a sandbox** for hostile code.

- Approving a checkout means trusting its code. Project code, checks and build steps run with network access and the settings you give them.
- Anything that can use your Docker daemon or run as your macOS user can bypass Cradle's separation.
- Services shared between worktrees keep data apart so branches don't collide. They don't protect the data from a malicious branch.

Within that boundary, please report anything that lets:

- a connected agent act beyond the checkouts it was given, or do something only the desktop may approve
- a repository's own files grant themselves access, such as host folders, credentials, the Docker socket or a shared service
- a web page or another device reach an environment that should only be available on this Mac
- the local HTTPS signing key leak, or sign a certificate for a name Cradle doesn't own
- credentials appear in logs, agent responses or diagnostics
- Cradle install an update or runtime download that fails its signature or checksum checks

Reports about code you approved doing what your own user account can already do are outside the boundary. The [engineering design](docs/Engineering.md) describes these rules in detail.

Problems in [Lighter](https://github.com/fieldwork-ai/lighter), Docker or mkcert belong with those projects. Tell us too if Cradle uses them unsafely.
