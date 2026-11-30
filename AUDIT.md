# Internal Security Review & On-Chain Regression (v1)

> **Status: internal review only.** This is not a third-party audit. No auditor (OtterSec / Neodyme / Halborn tier) has been commissioned yet; when one is, the report and the auditor's name will be added here and on <https://fairbackers.com/audit>.

Last updated: 2026-11-30 · Scope: `programs/flp-treasury/src/lib.rs` @ commit `df5b5b9` · Devnet program `HC1tsAyxoFKbtP1J4zXqHFHyC6QZkLYw4MVPAqp7Nzy4`

## 1. What was reviewed

| Item | Detail |
|---|---|
| Program | `flp-treasury` (Anchor 0.31), 18 instructions |
| Method | line-by-line permission review, constant-table review, read-only Devnet regression, full dry runs (launch → curve → graduation → migration → dividend claim → liquidity top-up → burn) |
| Out of scope | DBC / DAMM v2 / Token-2022 external programs, keeper host security, front-end |
| Result | on-chain state matches the source design; no unilateral fund exit found; limitations in §4 |

## 2. Permission boundary

Two signing gates only:

- `distributor` — bookkeeping: `record_launch`, `post_dividend_root`, `set_token_pool`
- the one-shot payer of `initialize_config`

Everything else is permissionless, but every destination is pinned by `config` and `seeds`: a caller can perform the protocol's work, never redirect it.

- No `set_*` setters — fees (1.5% curve / 0.5% post-migration), split (40/30/20/10), sub-token split (85/10/5), thresholds (20 SOL dividend, 20 SOL top-up), `FAIR_ADD_CAP` (500,000,000) are compile-time constants
- No pause / close / migrate / realloc / proxy-upgrade entry
- No mint, freeze, whitelist, blacklist, transfer tax (no Token-2022 TransferFee extension)
- Dividends: claim-only, Merkle proof + per-round `claim` PDA (no double claim), unclaimed rolls into the next round
- LP: program PDA + permanent lock; top-ups capped at 500M FAIR, then routed to burn
- Dev vest: 5% of genesis supply, cliff 180d, 10 tranches × 30d, read-only accounting (no withdrawal instruction)

## 3. Devnet on-chain regression — 22 / 22 passed

Read-only script, no transactions sent, compares live account state against the design:

```bash
# repo: flp-curve-lab/_audit_devnet_assert.mjs
PROXY=http://127.0.0.1:20848 RPC=https://devnet.helius-rpc.com/?api-key=... node _audit_devnet_assert.mjs
```

| ID | Assertion | Result |
|---|---|---|
| A01 | config PDA exists, owned by program | PASS |
| A02 | `config.fair_mint` == mother mint | PASS |
| A03 | `config.cp_amm_program` == canonical DAMM v2 | PASS |
| A04 | `config.fair_pool` == migrated DAMM pool | PASS |
| A05 | mother curve pinned, `dbc_config` owned by DBC | PASS |
| A06 | `config.distributor` == designated signer | PASS |
| A07 | `dev_vest_total` == 5% of genesis supply | PASS |
| A08 | `sol_buffer` system-owned | PASS |
| A09 | `liq_vault` program-owned, 0 data | PASS |
| A10 | `dividend_vault` program-owned | PASS |
| A11 | `ops_vault` program-owned | PASS |
| A12 | `buyback_buffer` system-owned | PASS |
| A13 | cumulative LP added ≤ 500M cap | PASS |
| A14 | `total_burned` > 0 (buyback+burn executed) | PASS |
| A15 | `supply + burned == initial supply` (real deflation) | PASS |
| A16 | mint / freeze authorities revoked | PASS |
| A17 | `dividend_auth` exists, non-default authority | PASS |
| A18 | upgrade authority readable | PASS |
| A19 | `stats` PDA exists, program-owned | PASS |
| A20 | dividend / liquidity thresholds parameterised, > 0 | PASS |
| A21 | locked LP NFT owned by Token-2022, amount 1 | PASS |
| A22 | `dbc_config` non-default (curve bound) | PASS |

## 4. Known limitations (disclosed)

1. **No third-party audit.** Internal review is not a substitute.
2. **`distributor` and the ops receiving address are single-signer on Devnet.** All three (`distributor` / `ops_dest` / `dividend_auth`) can be rotated to a multisig or cold wallet by the current holder signing, and will be before mainnet. They cannot change ratios or withdraw vaults.
3. **Dividends are claim-based, not auto-pushed.** Splitting, buyback-burn and liquidity top-up are permissionless and automatic; dividend payout needs the holder to submit a proof. Small holders may find claiming unprofitable because of rent — deliberate trade-off, no minimum share enforced.
4. **Thin liquidity around launch and migration.** Large sells move price hard. Common to any new pool, not a contract defect.
5. **Opening MEV.** Jito bundles reduce sandwich risk at pool creation and migration; they cannot protect the first seconds of trading.
6. **Anonymous team.** Telegram + public handle only, no legal entity to pursue.

## 5. Verifiable build (Devnet, green)

Byte-level match, not a repo link. Frozen source → deterministic Docker rebuild → upgrade the chain program to *that* artifact → compare hashes.

| Item | Value |
|---|---|
| Source commit | `ea99a55` (lib.rs identical to private repo `df5b5b9`) |
| Build image | `solanafoundation/solana-verifiable-build` (Solana v4.2.0, matches the program) |
| Build artifact | 565,976 B · sha256 `A7AF1578EAC27A89F797728266C85E3896DCC116EE18AFCAEEAB6DFADCC9448C` |
| Executable hash of artifact | `0b7caaafdf757ea4699ac917d78191a9537b144a214b111116b6be0031368db5` |
| On-chain program hash | `0b7caaafdf757ea4699ac917d78191a9537b144a214b111116b6be0031368db5` — **match** |
| Upgrade tx (slot 527973339) | `brzGwpAu5X48oGJgaQSj1rRojdSuQBf2gNdoXAw43xYpYki9Mm5knaZQm75dzWhD3RPAuvE6ycmDVrNnFdguDZA` |
| On-chain verify PDA | `9gFyXVXy4GdLPQWHA9KawFWgZJqhTxKCnUG8yF6dwBbc` (repo + commit + deployed slot) |
| Post-upgrade regression | 22 / 22 assertions still pass |

```bash
solana-verify get-executable-hash target/deploy/flp_treasury.so
solana-verify get-program-hash -u devnet HC1tsAyxoFKbtP1J4zXqHFHyC6QZkLYw4MVPAqp7Nzy4
```

solana-verify's remote worker currently accepts **mainnet only**, so the Devnet green rests on: local deterministic rebuild + on-chain byte comparison + the on-chain verify PDA. Mainnet will run the remote job and publish the job result.

## 6. Verify it yourself

```bash
solana -u <rpc> program show HC1tsAyxoFKbtP1J4zXqHFHyC6QZkLYw4MVPAqp7Nzy4   # Authority: none after mainnet renounce
solana -u <rpc> program dump HC1tsAyxoFKbtP1J4zXqHFHyC6QZkLYw4MVPAqp7Nzy4 x.so && sha256sum x.so
grep -n "pub fn set_" programs/flp-treasury/src/lib.rs      # expect: no output
grep -c "    pub fn " programs/flp-treasury/src/lib.rs      # expect: 18
solana-verify get-program-hash -u <rpc> HC1tsAyxoFKbtP1J4zXqHFHyC6QZkLYw4MVPAqp7Nzy4
```

Report security issues to @rocake118 on Telegram; paid by severity after confirmation.
