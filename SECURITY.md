# Security Policy

## Reporting a Vulnerability

If you discover a consensus divergence, cryptographic flaw, wallet/key exposure, P2P denial-of-service vector, or RPC authentication bypass in `fluxd-rust`, please **do not open a public GitHub issue**.

Instead, use GitHub's **Private Vulnerability Reporting** ("Security" tab -> "Report a vulnerability") on this repository, or contact the repository maintainer directly.

Please include:
- A clear description of the vulnerability and its impact.
- Affected commit SHA or release tag.
- Minimal reproduction steps or test vector (on regtest or unit test where possible).

## Scope

Security-critical areas prioritized for immediate response:
- Block, header, script, PoW, PoN, shielded, and FluxNode consensus validation
- Wallet encryption, key management, SSP 2-of-2 signing, timelock scripts and legacy vault withdrawals
- P2P message decoding, resource bounds, and eclipse/DoS defenses
- RPC authentication, cookie permissions, and bind/allowlist enforcement
- Storage crash durability and undo/flatfile consistency
