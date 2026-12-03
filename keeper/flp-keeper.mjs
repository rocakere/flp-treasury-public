#!/usr/bin/env node
/**
 * FLP keeper — graduation watcher + fee harvester.
 *
 * 1) 轮询 DBC 池：progress == 2 时自动发 migrateToDammV2
 * 2) 迁移后发 withdrawLeftover，把预留 5% 提到 creator
 * 3) 之后循环发 claimPoolFee，把 DAMM position 的 LP 费领回（SOL→sol_buffer，FAIR→pair_ata）
 *
 * 用法：
 *   RPC=https://api.mainnet-beta.solana.com \
 *   POOL=<dbc pool pubkey> \
 *   PAYER_KEY=./keys/keeper.json \
 *   DAMM_CONFIG=A8gMrEPJkacWkcb3DGwtJwTe16HktSEfvwtuDh2MCtck \
 *   FLP_IDL=../target/idl/flp_treasury.json \
 *   node flp-keeper.mjs
 *
 * 关键点：
 *   - position 的 NFT 不是标准 ATA，必须用 mint 在 Token-2022 下反查实际持有账户。
 *   - 状态写 .keeper-state/<pool>.json，成功即落盘，重启不会重复发。
 *   - 单次失败不退出，指数退避重试；连续 20 次失败才报警退出。
 */
import fs from 'fs';
import path from 'path';
import * as anchorPkg from '@coral-xyz/anchor';
import { Connection, Keypair, PublicKey, SystemProgram, sendAndConfirmTransaction } from '@solana/web3.js';
import {
  getAssociatedTokenAddressSync,
  TOKEN_2022_PROGRAM_ID,
  TOKEN_PROGRAM_ID,
  ASSOCIATED_TOKEN_PROGRAM_ID,
} from '@solana/spl-token';
import { DynamicBondingCurveClient } from '@meteora-ag/dynamic-bonding-curve-sdk';
import cpAmmPkg from '@meteora-ag/cp-amm-sdk';
import { planSolAmount, quoteAddLiquidity, submitAddLiquidity, confirmSig } from './add-liquidity.mjs';
import { ProxyAgent, setGlobalDispatcher } from 'undici';

// Proxied runners (devnet via local proxy) block websocket subscriptions, so anchor's
// .rpc() would time out even when the tx landed. Route every confirm through polling.
if (process.env.PROXY) setGlobalDispatcher(new ProxyAgent(process.env.PROXY));

const anchor = anchorPkg.default ?? anchorPkg;
const RPC = process.env.RPC || process.env.SOLANA_RPC_DEVNET || process.env.SOLANA_RPC || '';
if (!RPC) throw new Error('missing env RPC / SOLANA_RPC_DEVNET');
const POOL = new PublicKey(process.env.POOL || '');
const KEY = JSON.parse(fs.readFileSync(process.env.PAYER_KEY || 'keys/admin.json', 'utf8'));
const DAMM_CONFIG = new PublicKey(process.env.DAMM_CONFIG || 'A8gMrEPJkacWkcb3DGwtJwTe16HktSEfvwtuDh2MCtck');
const FLP_IDL = process.env.FLP_IDL || '../target/idl/flp_treasury.json';
const CP_AMM = new PublicKey(process.env.CP_AMM || 'cpamdpZCGKUy5JxQXB4dcpGPiikHawvSWAd6mEn1sGG');
const SOL = new PublicKey('So11111111111111111111111111111111111111112');
const T22 = new PublicKey('TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb');
const INTERVAL = Number(process.env.POLL_MS || 30_000);
const CLAIM_MS = Number(process.env.CLAIM_MS || 300_000);
const TOKEN_CLAIM_MS = Number(process.env.TOKEN_CLAIM_MS || 600_000);
const MAX_FAIL = Number(process.env.MAX_FAIL || 20);
// Liquidity top-up policy: 20–200 SOL per call, 20 SOL left in the buffer, 3 tries.
// Fully automatic: the keeper fires on its own once the buffer clears floor+min, no human
// command. Set FLP_AUTO_ADD_LIQ=0 to put it back into plan-only mode.
const AUTO_ADD_LIQ = Number(process.env.FLP_AUTO_ADD_LIQ ?? 1);
const ADD_LIQ_MS = Number(process.env.ADD_LIQ_MS || 3_600_000);
// Income-side auto loops (decision 10A): curve claims + split + burn. Out-side:
// withdraw_ops + claim_dev_vested are now auto legs too (both permissionless, dest
// pinned on-chain). Only the dividend root stays manual (Ledger signature by design).
const DBC = new PublicKey(process.env.DBC_PROGRAM || 'dbcij3LWUppWqq96dh6gJWwBifmcGfLSB5D4DuSMaqN');
const DBC_AUTH = new PublicKey('FhVo3mqL8PW5pH5U2CN4XE33DokiyZnUwuGpH2hmHLuM');
const CURVE_CLAIM_MS = Number(process.env.CURVE_CLAIM_MS || 600_000);
const SPLIT_MS = Number(process.env.SPLIT_MS || 600_000);
const BURN_MS = Number(process.env.BURN_MS || 900_000);
const BURN_SOL = Number(process.env.BURN_SOL || 0.02);
// Out-side auto legs: dev 5% vesting releases monthly, so a daily check is plenty;
// ops vault is pushed to config.ops_dest hourly. Both skip cheaply when empty.
const VEST_CLAIM_MS = Number(process.env.VEST_CLAIM_MS || 86_400_000);
const OPS_WITHDRAW_MS = Number(process.env.OPS_WITHDRAW_MS || 3_600_000);
const RENT_MIN = 890_880; // matches RENT_MIN_LAMPORTS in lib.rs

const conn = new Connection(RPC, 'confirmed');
const payer = Keypair.fromSecretKey(Uint8Array.from(KEY));
const client = new DynamicBondingCurveClient(conn, 'confirmed');
const amm = new cpAmmPkg.CpAmm(conn);

const stateDir = '.keeper-state';
fs.mkdirSync(stateDir, { recursive: true });
const statePath = path.join(stateDir, `${POOL.toBase58()}.json`);
const state = fs.existsSync(statePath)
  ? JSON.parse(fs.readFileSync(statePath, 'utf8'))
  : { migrated: false, withdrawn: false, claimSigs: [] };

const save = () => fs.writeFileSync(statePath, JSON.stringify(state, null, 2));
const log = (...a) => console.log(new Date().toISOString(), ...a);
let lastClaim = 0;
let lastTokenClaim = 0;
let lastRecord = 0;
let fails = 0;

const idl = JSON.parse(fs.readFileSync(FLP_IDL, 'utf8'));
const flpId = new PublicKey(idl.address);
const provider = new anchor.AnchorProvider(conn, new anchor.Wallet(payer), { commitment: 'confirmed' });
// Poll-based confirmation for every .rpc() (ws is blocked on proxied/devnet runners).
provider.sendAndConfirm = async (tx, signers = []) => {
  if (!tx.recentBlockhash) tx.recentBlockhash = (await conn.getLatestBlockhash()).blockhash;
  tx.feePayer = payer.publicKey;
  tx.partialSign(payer, ...signers);
  const sig = await conn.sendRawTransaction(tx.serialize(), { skipPreflight: false, maxRetries: 5 });
  return confirmSig(conn, sig);
};
const flp = new anchor.Program(idl, provider);
const pda = (s) => PublicKey.findProgramAddressSync([Buffer.from(s)], flpId)[0];

async function findLockedPosition(dammPool) {
  const accs = await conn.getProgramAccounts(CP_AMM, {
    filters: [{ memcmp: { offset: 8, bytes: dammPool.toBase58() } }],
  });
  // cp-amm decodes Position with snake_case fields: nft_mint, unlocked_liquidity,
  // permanent_locked_liquidity, vested_liquidity. Reading `nftMint` / `liquidity`
  // silently yields undefined, so keep the accessors here in one place.
  const liqOf = (pos) =>
    BigInt(pos.unlocked_liquidity?.toString?.() ?? 0) +
    BigInt(pos.permanent_locked_liquidity?.toString?.() ?? 0) +
    BigInt(pos.vested_liquidity?.toString?.() ?? 0);
  const positions = accs
    .map((a) => ({ addr: a.pubkey, pos: cpAmmPkg.cpAmmCoder.accounts.decode('Position', a.account.data) }))
    .filter((p) => p.pos.nft_mint && p.pos.nft_mint.toBase58() !== '11111111111111111111111111111111');
  // The permanently locked one is the only one with real liquidity; pick the largest.
  positions.sort((a, b) => (liqOf(a.pos) < liqOf(b.pos) ? 1 : liqOf(a.pos) > liqOf(b.pos) ? -1 : 0));
  return positions[0];
}

const nftCache = new Map();
async function nftAccountFor(mint, ownerPda = pda('config')) {
  if (nftCache.has(mint.toBase58())) return nftCache.get(mint.toBase58());
  let hit = null;
  try {
    const holders = await conn.getParsedProgramAccounts(T22, {
      filters: [{ memcmp: { offset: 0, bytes: mint.toBase58() } }],
    });
    const owner = ownerPda.toBase58();
    hit = holders.find((h) => h.account.data.parsed?.info?.owner === owner)?.pubkey ?? null;
  } catch (e) { /* public RPC blocks getProgramAccounts; fall through */ }
  if (!hit) {
    // The position NFT account is NOT a standard ATA. Recover it from the mint's own
    // history: the CreatePosition tx's postTokenBalances names the account directly.
    const sigs = await conn.getSignaturesForAddress(mint, { limit: 10 });
    for (const s of sigs.slice().reverse()) {
      const tx = await conn.getParsedTransaction(s.signature, { maxSupportedTransactionVersion: 0 }).catch(() => null);
      const entry = (tx?.meta?.postTokenBalances ?? []).find((b) => b.mint === mint.toBase58());
      if (entry) {
        const addr = tx.transaction.message.accountKeys[entry.accountIndex]?.pubkey ?? tx.transaction.message.accountKeys[entry.accountIndex];
        if (addr) { hit = new PublicKey(addr.toBase58 ? addr.toBase58() : addr); break; }
      }
    }
  }
  if (hit) nftCache.set(mint.toBase58(), hit);
  return hit;
}

/**
 * Errors that mean "nothing to do yet" rather than "something is broken":
 * NothingToSplit (6000 / fee still below one lamport), 6033 InsufficientLiquidity
 * (curve one lamport short of its ceiling), SlippageExceeded (6011). None of them
 * should burn the failure budget.
 */
const isSoftError = (e) => {
  const text = `${e?.message ?? ''} ${(e?.logs ?? []).join(' ')}`;
  return /NothingToSplit|Nothing to split|InsufficientLiquidity|SlippageExceeded|6033|6011|0x1791/i.test(text);
};

async function doRecordLaunches() {
  const tcs = await flp.account.tokenConfig.all();
  const pending = [];
  for (const { publicKey: tokenConfig, account: tc } of tcs) {
    if (!tc.dbcPool || tc.dbcPool.toBase58() === DEFAULT) continue;
    const launchReceipt = PublicKey.findProgramAddressSync(
      [Buffer.from('launch_receipt'), tc.mint.toBuffer()], flpId,
    )[0];
    pending.push({ tokenConfig, tc, launchReceipt });
  }
  if (!pending.length) return;
  const receipts = await conn.getMultipleAccountsInfo(pending.map((p) => p.launchReceipt), 'confirmed');
  for (let i = 0; i < pending.length; i++) {
    if (receipts[i]) continue;
    const { tokenConfig, tc, launchReceipt } = pending[i];
    try {
      const sig = await flp.methods.recordLaunch().accounts({
        config: pda('config'), stats: pda('stats'), tokenConfig,
        launchReceipt, mint: tc.mint, dbcPool: tc.dbcPool,
        authority: payer.publicKey, systemProgram: SystemProgram.programId,
      }).rpc();
      log('LAUNCH RECORDED', tc.mint.toBase58(), sig);
    } catch (e) {
      // 并发 keeper / 手工补登记造成 receipt 已存在时，下轮对账自然跳过。
      log('record launch skipped', tc.mint.toBase58(), e.message?.slice(0, 120));
    }
  }
}

/**
 * Child-token pools. Every launched token has its own `token_config` PDA and its own
 * DAMM v2 pool whose permanently locked position is owned by that PDA. Walk all of
 * them and claim the 85 / 10 / 5 split; the 5% leg lands in the FAIR liquidity vault.
 * Permissionless, so the keeper can push it without any creator signature.
 */
async function doClaimTokenFees() {
  const tcs = await flp.account.tokenConfig.all();
  let hits = 0;
  for (const { publicKey: tcAddr, account: tc } of tcs) {
    if (!tc.pool || tc.pool.toBase58() === '11111111111111111111111111111111') continue;
    try {
      const picked = await findLockedPosition(tc.pool);
      if (!picked) continue;
      let nftAcc = null;
      try { nftAcc = await nftAccountFor(picked.pos.nft_mint, tcAddr); } catch (e) { /* scan blocked */ }
      if (!nftAcc) {
        const ata = getAssociatedTokenAddressSync(picked.pos.nft_mint, tcAddr, true, T22);
        if (await conn.getAccountInfo(ata)) nftAcc = ata;
      }
      if (!nftAcc) continue;
      const st = await amm.fetchPoolState(tc.pool);
      const pairAta = getAssociatedTokenAddressSync(tc.mint, tcAddr, true, TOKEN_2022_PROGRAM_ID);
      const wsolAta = getAssociatedTokenAddressSync(SOL, tcAddr, true);
      const frAddr = PublicKey.findProgramAddressSync([Buffer.from('fee_route'), tc.mint.toBuffer()], flpId)[0];
      const frInfo = await conn.getAccountInfo(frAddr);
      const feeDest = frInfo ? new PublicKey(frInfo.data.subarray(40, 72)) : null;
      const sig = await flp.methods
        .claimTokenPoolFee()
        .accounts({
          payer: payer.publicKey,
          config: pda('config'),
          tokenMint: tc.mint,
          tokenConfig: tcAddr,
          wsolMint: SOL,
          pool: tc.pool,
          dammPoolAuthority: cpAmmPkg.derivePoolAuthority(),
          dammEventAuthority: PublicKey.findProgramAddressSync([Buffer.from('__event_authority')], CP_AMM)[0],
          dammProgram: CP_AMM,
          position: picked.addr,
          positionNftAccount: nftAcc,
          tokenAVault: st.tokenAVault,
          tokenBVault: st.tokenBVault,
          pairAta,
          wsolAta,
          solBuffer: pda('sol_buffer'),
          buybackBuffer: pda('buyback_buffer'),
          liqVault: pda('liq_vault'),
          creatorWallet: tc.creator,
          tokenProgram: TOKEN_2022_PROGRAM_ID,
          wsolTokenProgram: TOKEN_PROGRAM_ID,
          associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID,
          systemProgram: SystemProgram.programId,
          feeRoute: feeDest ? frAddr : null,
          feeDest,
        })
        .rpc();
      hits++;
      log('TOKEN CLAIMED', tcAddr.toBase58(), sig);
    } catch (e) {
      if (isSoftError(e)) continue; // fee below one lamport — try again next sweep
      log('token claim failed', tcAddr.toBase58(), e.message?.slice(0, 140));
    }
  }
  return hits;
}

/**
 * `auto_add_liquidity` takes a `min_fair_out` slippage guard for the half that is
 * swapped into FAIR inside the same transaction. Compute it off the live pool price
 * with a tolerance, so the keeper never passes a stale constant.
 */
function minFairOutFor(solInLamports, fairReserveRaw, solReserveRaw, toleranceBps = 100) {
  // Conservative lower bound off the live vault ratio; the on-chain swap reverts if
  // the realised FAIR out falls below this.
  const fair = BigInt(fairReserveRaw);
  const sol = BigInt(solReserveRaw);
  const din = BigInt(solInLamports);
  const out = (fair * din) / (sol + din);
  return (out * BigInt(10_000 - toleranceBps)) / 10_000n;
}

let lastLiq = 0;
let lastCurve = 0;
let lastSplit = 0;
let lastBurn = 0;
let lastVest = 0;
let lastOps = 0;
const dbcEvent = PublicKey.findProgramAddressSync([Buffer.from('__event_authority')], DBC)[0];
const cpEvent = PublicKey.findProgramAddressSync([Buffer.from('__event_authority')], CP_AMM)[0];
const DEFAULT = '11111111111111111111111111111111';

async function ensureAta(owner, mint, prog) {
  const ata = getAssociatedTokenAddressSync(mint, owner, true, prog);
  if (!(await conn.getAccountInfo(ata))) {
    const { createAssociatedTokenAccountInstruction } = await import('@solana/spl-token');
    const tx = new (await import('@solana/web3.js')).Transaction().add(
      createAssociatedTokenAccountInstruction(payer.publicKey, ata, owner, mint, prog)
    );
    await confirmSig(conn, await conn.sendTransaction(tx, [payer]));
  }
  return ata;
}

/** Mother-coin bonding-curve fee → sol_buffer (claim_curve_fee). */
async function doClaimMotherCurve() {
  const cfg = await flp.account.config.fetch(pda('config'));
  if (!cfg.dbcPool || cfg.dbcPool.toBase58() === DEFAULT) { log('mother curve: not bound, skip'); return; }
  const fairMint = cfg.fairMint;
  const fairAta = await ensureAta(pda('config'), fairMint, TOKEN_2022_PROGRAM_ID);
  const wsolAta = await ensureAta(pda('config'), SOL, TOKEN_PROGRAM_ID);
  const st = await client.state.getPool(cfg.dbcPool);
  const sig = await flp.methods.claimCurveFee().accounts({
    config: pda('config'), dbcConfig: cfg.dbcConfig, dbcPool: cfg.dbcPool,
    fairMint, wsolMint: SOL, fairAta, wsolAta,
    baseVault: st.poolState.baseVault, quoteVault: st.poolState.quoteVault,
    dbcPoolAuthority: DBC_AUTH, dbcEventAuthority: dbcEvent,
    dbcProgram: DBC, fairTokenProgram: TOKEN_2022_PROGRAM_ID, wsolTokenProgram: TOKEN_PROGRAM_ID,
    solBuffer: pda('sol_buffer'), payer: payer.publicKey,
    associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID, systemProgram: SystemProgram.programId,
  }).rpc();
  log('MOTHER CURVE CLAIMED', sig);
}

/** Every launched token's own bonding-curve fee → 85/10/5 (claim_token_curve_fee). */
async function doClaimChildCurves() {
  const tcs = await flp.account.tokenConfig.all();
  let hits = 0;
  for (const { publicKey: tcAddr, account: tc } of tcs) {
    if (!tc.dbcPool || tc.dbcPool.toBase58() === DEFAULT) continue;
    try {
      const st = await client.state.getPool(tc.dbcPool);
      const tokenAta = await ensureAta(tcAddr, tc.mint, TOKEN_2022_PROGRAM_ID);
      const wsolAta = await ensureAta(tcAddr, SOL, TOKEN_PROGRAM_ID);
      // If the creator bound a one-shot fee route (third exit), anchor auto-resolves the
      // fee_route PDA and then REQUIRES fee_dest; supply it or the claim reverts.
      const frAddr = PublicKey.findProgramAddressSync([Buffer.from('fee_route'), tc.mint.toBuffer()], flpId)[0];
      const frInfo = await conn.getAccountInfo(frAddr);
      const feeDest = frInfo ? new PublicKey(frInfo.data.subarray(40, 72)) : undefined;
      const sig = await flp.methods.claimTokenCurveFee().accounts({
        config: pda('config'), tokenMint: tc.mint, tokenConfig: tcAddr, wsolMint: SOL,
        tokenAta, wsolAta, tokenBaseVault: st.poolState.baseVault, tokenQuoteVault: st.poolState.quoteVault,
        dbcPool: tc.dbcPool, dbcProgram: DBC, dbcPoolAuthority: DBC_AUTH, dbcEventAuthority: dbcEvent,
        solBuffer: pda('sol_buffer'), buybackBuffer: pda('buyback_buffer'), opsVault: pda('ops_vault'),
        liqVault: pda('liq_vault'), creatorWallet: tc.creator,
        tokenBaseProgram: TOKEN_2022_PROGRAM_ID, wsolTokenProgram: TOKEN_PROGRAM_ID,
        systemProgram: SystemProgram.programId, payer: payer.publicKey,
        ...(feeDest ? { feeRoute: frAddr, feeDest } : { feeRoute: null, feeDest: null }),
      }).rpc();
      hits++;
      log('CHILD CURVE CLAIMED', tcAddr.toBase58(), sig);
    } catch (e) {
      if (isSoftError(e)) continue;
      log('child curve claim failed', tcAddr.toBase58(), e.message?.slice(0, 140));
    }
  }
  return hits;
}

/** Split sol_buffer 40/30/20/10 into burn/dividend/liq/ops. */
async function doSplit() {
  const sig = await flp.methods.splitSolFees().accounts({
    config: pda('config'), solBuffer: pda('sol_buffer'), buybackBuffer: pda('buyback_buffer'),
    dividendVault: pda('dividend_vault'), liqVault: pda('liq_vault'), opsVault: pda('ops_vault'),
    systemProgram: SystemProgram.programId,
  }).rpc();
  log('SPLIT 4321', sig);
}

/** Buy FAIR with parked buyback SOL and burn it (real supply reduction). */
async function doBurn() {
  const cfg = await flp.account.config.fetch(pda('config'));
  const buyback = pda('buyback_buffer');
  const bal = await conn.getBalance(buyback);
  const want = BigInt(Math.round(BURN_SOL * 1e9));
  const amount = bal > 890_880n ? (want < BigInt(bal) - 890_880n ? want : BigInt(bal) - 890_880n) : 0n;
  if (amount <= 0n) { log('burn: buyback below rent, skip'); return; }
  const fairMint = cfg.fairMint;
  const fairPool = cfg.fairPool;
  const st = await amm.fetchPoolState(fairPool);
  const BN = (await import('bn.js')).default;
  const q = amm.getQuote({
    inAmount: new BN(amount.toString()), inputTokenMint: SOL, slippage: 300, poolState: st,
    currentTime: Math.floor(Date.now() / 1000), currentSlot: 0, tokenADecimal: 6, tokenBDecimal: 9,
  });
  const minOut = BigInt(q.minSwapOutAmount.toString());
  const fairAta = getAssociatedTokenAddressSync(fairMint, pda('config'), true, TOKEN_2022_PROGRAM_ID);
  const wsolAta = getAssociatedTokenAddressSync(SOL, pda('config'), true, TOKEN_PROGRAM_ID);
  const sig = await flp.methods.burnFairFromBuyback(new BN(amount.toString()), new BN(minOut.toString())).accounts({
    payer: payer.publicKey, config: pda('config'), fairMint, wsolMint: SOL,
    fairAta, wsolAta, buybackBuffer: buyback, pool: fairPool,
    dammPoolAuthority: cpAmmPkg.derivePoolAuthority(),
    tokenAVault: st.tokenAVault, tokenBVault: st.tokenBVault,
    dammEventAuthority: cpEvent, dammProgram: CP_AMM,
    fairTokenProgram: TOKEN_2022_PROGRAM_ID, wsolTokenProgram: TOKEN_PROGRAM_ID,
    associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID, systemProgram: SystemProgram.programId,
  }).rpc();
  log('BURNED', sig, '| lamports', amount.toString());
}

/**
 * Top up the FAIR/W-SOL pool from `sol_buffer`, once the buffer clears the 20 SOL floor
 * plus a 20 SOL minimum slice. The four amounts are quoted off the live pool every time;
 * nothing is cached. Runs unattended — the distributor key in PAYER_KEY is the only
 * signature the instruction accepts.
 */
async function doAddLiquidity() {
  const cfg = await flp.account.config.fetch(pda('config'));
  const bufBal = await conn.getBalance(pda('sol_buffer'));
  const solAmount = planSolAmount(bufBal);
  if (!solAmount) {
    log(`liq: buffer ${(bufBal / 1e9).toFixed(4)} SOL — below floor+min, skip`);
    return;
  }
  // H2：加池腿与 burn 腿同口径——每轮链上读 cfg.fairPool / cfg.fairMint，
  // state 文件只作断言参照，不一致即拒发（防 state 陈旧把币卖进错池）。
  const fairPool = cfg.fairPool;
  const fairMint = cfg.fairMint;
  if (state.dammPool && !fairPool.equals(new PublicKey(state.dammPool))) {
    log('liq: state.dammPool 与链上 cfg.fairPool 不一致，拒发'); return;
  }
  if (state.fairMint && !fairMint.equals(new PublicKey(state.fairMint))) {
    log('liq: state.fairMint 与链上 cfg.fairMint 不一致，拒发'); return;
  }
  const plan = await quoteAddLiquidity({ conn, cpAmm: { client: amm, pkg: cpAmmPkg }, pool: fairPool, solAmount });
  log(
    `LIQ PLAN | sol ${Number(plan.solAmount) / 1e9} | delta ${plan.liquidityDelta} | ` +
      `aMax ${plan.tokenAMax} | bMax ${plan.tokenBMax} | minFairOut ${plan.minFairOut}`
  );
  if (!AUTO_ADD_LIQ) {
    log('liq: plan only (FLP_AUTO_ADD_LIQ=0)');
    return;
  }
  for (let attempt = 1; attempt <= 3; attempt++) {
    try {
      const sig = await submitAddLiquidity({
        conn,
        flp,
        amm,
        cpAmmPkg,
        payer,
        config: pda('config'),
        fairMint,
        fairPool,
        plan,
      });
      log('LIQ ADDED', sig);
      return;
    } catch (e) {
      log(`liq attempt ${attempt}/3 failed`, e.message?.slice(0, 140));
    }
  }
}

/**
 * Dev 5% vesting release (claim_dev_vested). Permissionless; tokens can only land in
 * config.dev_beneficiary (ATA constraint on-chain). Pre-computes the claimable amount
 * client-side so we never send a tx before day 210 / between monthly unlocks.
 * If the beneficiary ATA is missing the keeper creates it here (payer funds ~0.002 SOL
 * rent once) — same ensureAta helper the curve legs use; the runbook's manual pre-create
 * stays valid as a belt-and-braces alternative.
 */
async function doClaimDevVested() {
  try {
    const cfg = await flp.account.config.fetch(pda('config'));
    const now = BigInt(Math.floor(Date.now() / 1000));
    const start = BigInt(cfg.devVestStart.toString());
    const elapsed = now > start ? now - start : 0n;
    const cliff = 180n * 86400n, period = 30n * 86400n, releases = 10n;
    const periods = elapsed < cliff ? 0n : ((elapsed - cliff) / period > releases ? releases : (elapsed - cliff) / period);
    const vested = (BigInt(cfg.devVestTotal.toString()) * periods) / releases;
    const claimable = vested - BigInt(cfg.devVestClaimed.toString());
    if (claimable <= 0n) { log(`vest: periods ${periods}/10, nothing claimable, skip`); return; }
    const devVault = pda('dev_vault');
    const devAta = getAssociatedTokenAddressSync(cfg.fairMint, devVault, true, TOKEN_2022_PROGRAM_ID);
    if (!(await conn.getAccountInfo(devAta))) { log('vest: dev_ata missing (leftover not withdrawn?), skip'); return; }
    const beneficiaryAta = await ensureAta(cfg.devBeneficiary, cfg.fairMint, TOKEN_2022_PROGRAM_ID);
    const sig = await flp.methods.claimDevVested().accounts({
      config: pda('config'),
      payer: payer.publicKey,
      fairMint: cfg.fairMint,
      devVault,
      devAta,
      devBeneficiary: cfg.devBeneficiary,
      beneficiaryAta,
      tokenProgram: TOKEN_2022_PROGRAM_ID,
      associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID,
      systemProgram: SystemProgram.programId,
    }).rpc();
    log('DEV VESTED CLAIMED', sig, '| raw', claimable.toString());
  } catch (e) {
    if (isSoftError(e)) { log('vest: soft skip'); return; }
    log('vest claim failed', e.message?.slice(0, 140));
  }
}

/**
 * Push the ops bucket to its pinned destination (withdraw_ops). Permissionless, no
 * signer but the fee payer; on-chain keeps the 890_880-lamport rent floor and pins the
 * destination to config.ops_dest (mainnet: the Squads 2/3 vault). Direct lamport
 * rebalance inside the program, so a data-carrying multisig vault receives fine.
 */
async function doWithdrawOps() {
  try {
    const bal = await conn.getBalance(pda('ops_vault'));
    if (bal <= RENT_MIN) { log('ops: vault at rent floor, skip'); return; }
    const cfg = await flp.account.config.fetch(pda('config'));
    const sig = await flp.methods.withdrawOps().accounts({
      config: pda('config'),
      opsVault: pda('ops_vault'),
      opsDest: cfg.opsDest,
    }).rpc();
    log('OPS WITHDRAWN', sig, '| lamports', bal - RENT_MIN, '→', cfg.opsDest.toBase58());
  } catch (e) {
    if (isSoftError(e)) return;
    log('ops withdraw failed', e.message?.slice(0, 140));
  }
}

async function doClaim() {
  const dammPool = new PublicKey(state.dammPool);
  const fairMint = new PublicKey(state.fairMint);
  const st = await amm.fetchPoolState(dammPool);
  const picked = await findLockedPosition(dammPool);
  if (!picked) { log('claim: no position found'); return; }
  let nftAcc = null;
  try { nftAcc = await nftAccountFor(picked.pos.nft_mint); } catch (e) { log('claim: holder scan unavailable, fall back to ATA'); }
  if (!nftAcc) {
    const ata = getAssociatedTokenAddressSync(picked.pos.nft_mint, pda('config'), true, T22);
    if (await conn.getAccountInfo(ata)) nftAcc = ata;
  }
  if (!nftAcc) { log('claim: nft holder not found'); return; }

  const config = pda('config');
  const solBuffer = pda('sol_buffer');
  const fairAta = getAssociatedTokenAddressSync(fairMint, config, true, TOKEN_2022_PROGRAM_ID);
  const wsolAta = getAssociatedTokenAddressSync(SOL, config, true);
  const poolAuthority = cpAmmPkg.derivePoolAuthority();
  const eventAuthority = PublicKey.findProgramAddressSync([Buffer.from('__event_authority')], CP_AMM)[0];

  const before = await conn.getBalance(solBuffer);
  const sig = await flp.methods
    .claimPoolFee()
    .accounts({
      payer: payer.publicKey,
      config,
      fairMint,
      wsolMint: SOL,
      position: picked.addr,
      positionNftAccount: nftAcc,
      pairAta: fairAta,
      wsolAta,
      tokenAVault: st.tokenAVault,
      tokenBVault: st.tokenBVault,
      pool: dammPool,
      dammPoolAuthority: poolAuthority,
      dammEventAuthority: eventAuthority,
      dammProgram: CP_AMM,
      solBuffer,
      fairTokenProgram: TOKEN_2022_PROGRAM_ID,
      wsolTokenProgram: TOKEN_PROGRAM_ID,
      associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID,
      systemProgram: SystemProgram.programId,
    })
    .rpc();
  const after = await conn.getBalance(solBuffer);
  log('CLAIMED', sig, '| sol_buffer delta', after - before);
  state.claimSigs.push(sig);
  state.lastClaimAt = new Date().toISOString();
  save();
}

async function tick() {
  const st = await client.state.getPool(POOL);
  const ps = st.poolState;
  const progress = Number(ps.migrationProgress.toString());

  if (!state.migrated) {
    if (progress < 2) {
      log(`waiting: progress=${progress} quote=${ps.quoteReserve.toString()} migrated=${ps.isMigrated}`);
      return;
    }
    log('progress=2 detected → migrateToDammV2');
    const r = await client.migration.migrateToDammV2({ payer: payer.publicKey, pool: POOL, dammConfig: DAMM_CONFIG });
    const sig = await sendAndConfirmTransaction(conn, r.transaction, [payer], { commitment: 'confirmed' });
    log('MIGRATED', sig);
    state.migrated = true;
    state.migrateSig = sig;
    state.dammPool = ps.dammV2Pool?.toBase58?.() || ps.dammPool?.toBase58?.() || null;
    state.fairMint = ps.baseMint?.toBase58?.() || null;
    if (!state.dammPool || !state.fairMint) log('WARN: dammPool/fairMint unresolved, claim step disabled');
    save();
    return;
  }

  if (!state.withdrawn) {
    log('post-migration → withdrawLeftover');
    try {
      const tx = await client.migration.withdrawLeftover({ payer: payer.publicKey, pool: POOL });
      const sig = await sendAndConfirmTransaction(conn, tx, [payer], { commitment: 'confirmed' });
      log('LEFTOVER WITHDRAWN', sig);
      state.withdrawSig = sig;
    } catch (e) {
      // 6026 = LeftoverHasBeenWithdraw：已被人工/提前提过，幂等跳过，不阻塞后续步骤
      const msg = String(e?.message ?? e);
      if (/6026|LeftoverHasBeenWithdraw/.test(msg)) log('leftover already withdrawn elsewhere, skip');
      else throw e;
    }
    state.withdrawn = true;
    save();
  }

  if (!state.dammPool || !state.fairMint) return;
  if (Date.now() - lastRecord >= 60_000) {
    lastRecord = Date.now();
    await doRecordLaunches();
  }
  if (Date.now() - lastClaim >= CLAIM_MS) {
    lastClaim = Date.now();
    await doClaim();
  }
  if (Date.now() - lastTokenClaim >= TOKEN_CLAIM_MS) {
    lastTokenClaim = Date.now();
    await doClaimTokenFees();
  }
  if (Date.now() - lastLiq >= ADD_LIQ_MS) {
    lastLiq = Date.now();
    await doAddLiquidity();
  }
  if (Date.now() - lastCurve >= CURVE_CLAIM_MS) {
    lastCurve = Date.now();
    await doClaimMotherCurve();
    await doClaimChildCurves();
  }
  if (Date.now() - lastSplit >= SPLIT_MS) {
    lastSplit = Date.now();
    await doSplit();
  }
  if (Date.now() - lastBurn >= BURN_MS) {
    lastBurn = Date.now();
    await doBurn();
  }
  if (Date.now() - lastVest >= VEST_CLAIM_MS) {
    lastVest = Date.now();
    await doClaimDevVested();
  }
  if (Date.now() - lastOps >= OPS_WITHDRAW_MS) {
    lastOps = Date.now();
    await doWithdrawOps();
  }
}

// 自愈：devnet 重置或人工提过 leftover 后，state.withdrawn 可能失真。
// 启动时若已迁移但 dev_ata 为空 → 重新武装 withdrawLeftover；已有钱则保持 withdrawn。
if (state.migrated && state.fairMint) {
  const devAtaChk = getAssociatedTokenAddressSync(new PublicKey(state.fairMint), pda('dev_vault'), true, TOKEN_2022_PROGRAM_ID);
  const devBalChk = await conn.getTokenAccountBalance(devAtaChk).catch(() => null);
  const funded = !!devBalChk && Number(devBalChk.value.amount) > 0;
  if (!funded && state.withdrawn) { state.withdrawn = false; save(); log('dev_ata empty → re-arm withdrawLeftover'); }
  if (funded && !state.withdrawn) { state.withdrawn = true; save(); log('dev_ata already funded → mark withdrawn'); }
}

log('keeper up | rpc', RPC, '| pool', POOL.toBase58(), '| payer', payer.publicKey.toBase58());

while (true) {
  try {
    await tick();
    fails = 0;
  } catch (e) {
    if (isSoftError(e)) {
      log(`soft: ${e.message?.slice(0, 120)} — keep polling`);
      await new Promise((r) => setTimeout(r, INTERVAL));
      continue;
    }
    fails++;
    log(`FAIL #${fails}: ${e.message?.slice(0, 160)}`);
    if (fails >= MAX_FAIL) { log('too many failures, exiting'); process.exit(1); }
    await new Promise((r) => setTimeout(r, Math.min(INTERVAL * 2 ** Math.min(fails, 4), 300_000)));
    continue;
  }
  await new Promise((r) => setTimeout(r, INTERVAL));
}
