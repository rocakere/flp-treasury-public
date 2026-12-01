# Internal Security Review & On-Chain Regression (v1)

> **Status: internal review only.** This is not a third-party audit. No auditor (OtterSec / Neodyme / Halborn tier) has been commissioned yet; when one is, the report and the auditor's name will be added here and on <https://fairbackers.com/audit>.

Last updated: 2026-11-30 · Scope: `programs/flp-treasury/src/lib.rs` @ commit `df5b5b9` · Devnet program `HC1tsAyxoFKbtP1J4zXqHFHyC6QZkLYw4MVPAqp7Nzy4`

## 1. What was reviewed

| Item | Detail |
|---|---|
| Program | `flp-treasury` (Anchor 0.31), 27 instructions |
| Method | line-by-line permission review, constant-table review, read-only Devnet regression, full dry runs (launch → curve → graduation → migration → dividend claim → liquidity top-up → burn) |
| Out of scope | DBC / DAMM v2 / Token-2022 external programs, keeper host security, front-end |
| Result | on-chain state matches the source design; no unilateral fund exit found; limitations in §4 |

## 2. Permission boundary

**Immutable = the economics.** 40/30/20/10 split, sub-token 85/10/5, `FAIR_ADD_CAP` 500,000,000, dev reserve (180-day cliff + 10 × 30-day tranches), permanent LP lock, no mint / freeze / transfer tax — compile-time constants, no on-chain entry to change them.

**Mutable surface = three classes, each signature-gated:**

| Surface | Who signs | Bound |
|---|---|---|
| `set_dividend_threshold`, `set_liq_topup_threshold` | `config.distributor` (`require_keys_eq!`) | `threshold > 0`; ratios and destinations unaffected |
| `set_treasury` kind 0 / kind 1 | current `ops_dest` / current `distributor` | rotates a destination address only (multisig / cold wallet) |
| `set_dividend_auth` | current `dividend_auth.authority` | rotates the dividend signer |
| `set_token_fee_route` | that token's `creator` (one-shot `init`) | second call fails (PDA exists) |
| `set_fair_curve`, `set_token_curve`, `set_token_pool`, `bind_token_curve`, `bind_token_pool` | `distributor` | one-shot pin; accounts must be owned by DBC / `cp_amm_program` |

**Everything else is permissionless "do the protocol's work"**: `split_sol_fees`, `burn_fair_from_buyback`, `auto_add_liquidity`, `sweep_liquidity`, `swap_bucket_to_sol`, `claim_curve_fee`, `claim_pool_fee`, `claim_token_curve_fee`, `claim_token_pool_fee`, `claim_dividend`, `claim_dev_vested`, `withdraw_ops`, plus one-shot inits. Every destination is pinned by `config` / `seeds` / `require_keys_eq!`, so a caller executes but never redirects.

- Dividends: Merkle proof, per-round `claim` PDA (no double claim); unclaimed rolls into the next round
- Dev vest: permissionless trigger, pays only the beneficiary written into `config`, 180d cliff then 10 tranches
- LP: program PDA + permanent lock; top-ups capped at 500M FAIR, then routed to burn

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
2. **The operations address is a multisig; `distributor` is the keeper hot key.** `ops_dest` is held by a 2-of-3 multisig (Squads v4): spending needs 2 of the 3 signers, while anyone may push the `ops_vault` balance to it — the destination is pinned in `config` and cannot be redirected by the caller. `distributor` must stay a single-signer keeper hot key (auto liquidity top-up and post-cap cleanup need it to sign live), so a multisig there would stall automation; its risk surface is item 7. `dividend_auth` is an independent signing authority and can be a cold wallet or multisig. All three rotate only by the current holder signing. They cannot change ratios or withdraw vaults. On Devnet all three are still test hot keys; mainnet writes them per the above.
3. **Dividends are claim-based, not auto-pushed.** Splitting, buyback-burn and liquidity top-up are permissionless and automatic; dividend payout needs the holder to submit a proof. Small holders may find claiming unprofitable because of rent — deliberate trade-off, no minimum share enforced.
4. **Thin liquidity around launch and migration.** Large sells move price hard. Common to any new pool, not a contract defect.
5. **Opening MEV.** Jito bundles reduce sandwich risk at pool creation and migration; they cannot protect the first seconds of trading.
6. **Anonymous team.** Telegram + public handle only, no legal entity to pursue.
7. **Two thresholds are adjustable.** Dividend and top-up thresholds are set by `distributor` (currently 20 SOL; code requires only `> 0`), so the dividend-round timetable can be delayed. Ratios, destinations and caps are unaffected. Because `distributor` is the keeper hot key signing live, this is the hot-key risk surface: a leaked key could only move these two thresholds, never the ratios or the vaults.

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
solana-verify get-program-hash -u <rpc> HC1tsAyxoFKbtP1J4zXqHFHyC6QZkLYw4MVPAqp7Nzy4   # expect 0b7caaaf…
grep -c "    pub fn " programs/flp-treasury/src/lib.rs      # expect 27
grep -n "require_keys_eq!(" programs/flp-treasury/src/lib.rs # every set_* is signature-gated
```

## 7. Out-of-band anchor & frontend guard

Permanent manifest on Arweave (immutable, undeletable): <https://arweave.net/CsaxNDReYrAEVsnwHvv8yh1LV7BR5XNj3XE1RMNf6q3W>
(mirror: `https://gateway.irys.xyz/CsaxNDReYrAEVsnwHvv8yh1LV7BR5XNj3XE1RMNf6q3W`, sha256 `35360900a58a9b3dd76a3fd05071bbd34a084fb8d656dbf8d0498b9438e9c2f9`).
It pins program ID, mother mint, config/stats PDAs, build hash, source commit and verify PDA for devnet; the mainnet manifest is republished at launch with `scripts/publish-manifest-arweave.mjs` in the site repo. Before signing, users compare the program ID in their wallet popup against this manifest — it stays trustworthy even if the website or DNS is compromised.

Frontend code-layer guard (site repo `lib/chain-guard.ts`): on every load the page derives config/stats PDAs from `PROGRAM_ID` via `findProgramAddressSync`, compares them with the configured values and reads the on-chain account owner; any mismatch raises a site-wide red banner and disables all signing entry points (launch / trade / dividend claim). Single-address env tampering self-exposes; wholesale `PROGRAM_ID` replacement is covered by the Arweave anchor above.

Report security issues to @rocake118 on Telegram; paid by severity after confirmation.
