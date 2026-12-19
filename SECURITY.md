# Security policy

TauX is an early alpha and has not had an external security review. Please do not rely on it for sensitive accounts yet.

## Reporting a vulnerability

Please report security problems privately, not in a public issue. Use the "Report a vulnerability" button under this repository's Security tab. I will respond as soon as I can, but this is a single-maintainer project, so replies may be slow.

## Security notes

- The Chromium sandbox is enabled by default. The "lite" memory profile turns off the sandbox and site isolation to save memory, and is not recommended for banking or other sensitive logins.
- Site isolation is on by default.
- No API key is bundled with the app.
