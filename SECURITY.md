# Security Policy

## Reporting a Vulnerability

If you discover a security vulnerability in ShadowFileSync (such as credential leakage, path traversal, symlink escape, or command injection), please **do not** open a public issue.

Instead, report it privately via GitHub Security Advisories or directly to the maintainers with:

- A description of the vulnerability and affected platform(s).
- Minimal reproduction steps or a proof-of-concept.
- Any suggested fix or mitigation.

## Security Design Notes

- Passwords, SSH private keys/passphrases, and Google OAuth secrets are never written into task JSON or FreeFileSync XML files.
- Child processes and OS default handlers launched by ShadowFileSync have all `SFS_*` environment variables stripped by default.
- Local file operations use `O_NOFOLLOW` / reparse-point checks and private atomic staging files before committing replacements.
- Opening `.ffs_gui`, `.ffs_batch`, or `.ffs_real` via file associations enters edit/preview mode and never executes synchronization or embedded commands automatically.
