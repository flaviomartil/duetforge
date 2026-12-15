# Security policy

Security fixes target the current main branch. Use a dedicated browser profile and keep the HTTP service and browser debugging port on loopback. Anyone with access to the debugging port can control the session.

## Reporting a vulnerability

Use [GitHub private vulnerability reporting](https://github.com/flaviomartil/duetforge/security/advisories/new) when available. If the form is unavailable, open an issue titled **Private security contact requested** with only a way to contact you privately. Wait for a private channel before sharing details.

Include the affected revision, platform, impact and a minimal reproduction with synthetic data. Never post credentials, private prompts, profile directories, screenshots containing account data, raw browser traces or ledger contents.

## Local data

Keep `DUETFORGE_HOME`, owner keys, cookies, session files, policy files and generated reports outside the checkout. If a credential leaks, revoke or rotate it promptly. Removing a file from the latest commit leaves older copies in history.

Overnight adapters are executables chosen by the operator. Review the command, implementation and access controls before enabling one. A dry run still launches the adapter. The runner itself provides no process sandbox.
