# flp-treasury — public source snapshot

This repository is the **verifiable source mirror** of the FLP treasury program.
It contains only what is needed to reproduce the deployed bytes:

- `Anchor.toml`, `Cargo.toml`, `Cargo.lock`
- `programs/flp-treasury/`

Rebuild and check any deployment:

```bash
solana-verify build --library-name flp_treasury
# or, against a specific deployment:
solana-verify verify-from-repo -u <RPC> --program-id 9XE6R83umBfHy8th49qLtNv1zhvfhmKHDNyHQTPvFmsP \
  https://github.com/rocakere/flp-treasury-public --commit-hash <commit>
```

The deployable binary is never committed here: the verifier rebuilds it in a
pinned Docker image (see `[workspace.metadata.cli] solana = "4.2.0"`).
