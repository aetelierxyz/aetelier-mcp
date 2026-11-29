# Security Policy

## Reporting a vulnerability

Please report security issues **privately** — do not open a public issue for a
suspected vulnerability.

- Use GitHub **Private vulnerability reporting** (this repo →
  *Security* → *Report a vulnerability*) with a description, reproduction steps,
  and impact.

We aim to acknowledge a report within 3 business days and to keep you updated as
we investigate. Please give us a reasonable window to release a fix before any
public disclosure.

## Scope

This repository is `aetelier-mcp` — a stateless client that speaks to the Aetelier
platform's APIs, run locally over stdio or hosted over Streamable HTTP. Relevant reports include: credential or token handling in the
client, unsafe request construction, or a way the client could leak a user's API
key. Findings in the platform services themselves (overseer, overdex, overwatch,
payments) are also welcome here and will be routed to the right team.

## Handling credentials

`aetelier-mcp` authenticates with an **API key** you create in the webapp
(Settings → Security). Treat it as a password: keep it out of shared configs and
version control, and revoke it from that same page if it is exposed. Keys are
scoped to your account and time-limited.
