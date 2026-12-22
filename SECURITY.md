# Security

keeptty sees everything your terminals print, keeps 30 days of history and, with Keyless, holds the keys your agents use. We take reports seriously.

**Please don't open a public issue for a security problem.** Use GitHub's private vulnerability reporting instead: [Report a vulnerability](https://github.com/colorgpt/keeptty/security/advisories/new). We aim to reply within 3 days.

Useful to include: the version (`keeptty --version` or the commit), your OS, what an attacker needs (another local user? a program in a pane? a malicious web page an agent reads?), and the steps.

What keeptty does and doesn't promise is written down in [docs/features.md](docs/features.md) (Limits) and [docs/keyless.md](docs/keyless.md). In short: history encryption protects copies of your disk, not against programs running as you; the MCP sharing rules guide agents but aren't a sandbox; Keyless agents only hold stand-in keys, but a program that ignores the proxy isn't blocked.
