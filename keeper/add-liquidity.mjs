/**
 * Liquidity top-up planner for `auto_add_liquidity`.
 *
 * Policy agreed with the owner:
 *   - triggered by the keeper, not by a human click
 *   - one call spends between 20 and 200 SOL, and always leaves a 20 SOL floor
 *     in `sol_buffer` so the older claim paths keep working
 *   - retry up to 3 times per attempt, then back off to the next interval
 *
 * The four numbers the instruction needs are derived from the live pool, never from
 * constants: a stale `liquidity_delta` reverts on-chain, and a stale `min_fair_out`
 * either reverts or lets a sandwich take the buy half.
 */
import BN from 'bn.js';
import {
  PublicKey,
  Keypair,
  Transaction,
  SystemProgram,
} from '@solana/web3.js';
import {
  createInitializeMintInstruction,
  MINT_SIZE,
  getMinimumBalanceForRentExemptMint,
  getAssociatedTokenAddressSync,
  TOKEN_2022_PROGRAM_ID,
  TOKEN_PROGRAM_ID,
  ASSOCIATED_TOKEN_PROGRAM_ID,
} from '@solana/spl-token';

const SYSTEM = new PublicKey('11111111111111111111111111111111');

export const SOL = 1_000_000_000n;

// Mainnet policy is 20 SOL floor / 20 SOL min top-up. Devnet runs on Devnet-sized money, so
// both numbers can be overridden by env without touching the code that ships to mainnet.
const _floorSol = process.env.FLP_ADD_LIQ_FLOOR_SOL ? Number(process.env.FLP_ADD_LIQ_FLOOR_SOL) : 20;
const _minSol = process.env.FLP_ADD_LIQ_MIN_SOL ? Number(process.env.FLP_ADD_LIQ_MIN_SOL) : 20;
const _maxSol = process.env.FLP_ADD_LIQ_MAX_SOL ? Number(process.env.FLP_ADD_LIQ_MAX_SOL) : 200;

export const BUFFER_FLOOR = BigInt(Math.round(_floorSol * 1e9)); // never spend this
export const LIQ_MIN = BigInt(Math.round(_minSol * 1e9));       // smallest worthwhile top-up
export const LIQ_MAX = BigInt(Math.round(_maxSol * 1e9));       // hard cap per call

// Poll-based confirmation (no websocket): devnet / proxied runners often block ws
// subscriptions, which makes anchor's .rpc() time out even when the tx landed.
export async function confirmSig(conn, sig) {
  for (let i = 0; i < 60; i++) {
    const st = (await conn.getSignatureStatuses([sig])).value[0];
    if (st && (st.confirmationStatus === 'confirmed' || st.confirmationStatus === 'finalized')) {
      if (st.err) throw new Error(`tx failed: ${JSON.stringify(st.err)}`);
      return sig;
    }
    await new Promise((r) => setTimeout(r, 1500));
  }
  throw new Error(`tx unconfirmed: ${sig}`);
}
async function rpcPoll(conn, builder, payer, signers = []) {
  const tx = await builder.transaction();
  tx.feePayer = payer.publicKey;
  tx.recentBlockhash = (await conn.getLatestBlockhash()).blockhash;
  tx.partialSign(payer, ...signers);
  return confirmSig(conn, await conn.sendRawTransaction(tx.serialize(), { skipPreflight: false, maxRetries: 5 }));
}
export const TOL_BPS = 300n;             // 3% slippage on the swapped half
// On-chain hard cap of cumulative FAIR added to pools (config.fair_added_to_pools).
export const FAIR_ADD_CAP = 500_000_000n * 1_000_000n;

/** How much of `sol_buffer` this call may spend, or null if it is not worth it yet. */
export function planSolAmount(bufferLamports) {
  const spendable = BigInt(bufferLamports) - BUFFER_FLOOR;
  if (spendable < LIQ_MIN) return null;
  return spendable > LIQ_MAX ? LIQ_MAX : spendable;
}

/**
 * Full parameter set for one `auto_add_liquidity` call.
 * `cpAmm` is the SDK module: its helpers take positional args.
 */
export async function quoteAddLiquidity({ conn, cpAmm, pool, solAmount }) {
  const st = await cpAmm.client.fetchPoolState(pool);
  const buyPart = (solAmount * 5000n) / 10000n; // LIQUIDITY_VAULT_SIDE
  const keepPart = solAmount - buyPart;

  const bal = async (k) => BigInt((await conn.getTokenAccountBalance(new PublicKey(k))).value.amount);
  const fairReserve = await bal(st.tokenAVault.toString());
  const solReserve = await bal(st.tokenBVault.toString());

  // B1: the buy half executes INSIDE auto_add_liquidity before the liquidity is added,
  // so the add happens at the POST-buy price. Quote delta / tokenAMax at that price,
  // not the stale pre-buy sqrtPrice (constant-product: sqrtPrice *= (y+buy)/y).
  const postSqrt = solReserve > 0n
    ? (BigInt(st.sqrtPrice.toString()) * (solReserve + buyPart)) / solReserve
    : BigInt(st.sqrtPrice.toString());

  const delta = BigInt(
    cpAmm.pkg
      .getLiquidityDeltaFromAmountB(
        new BN(keepPart.toString()),
        new BN(cpAmm.pkg.MIN_SQRT_PRICE.toString()),
        new BN(postSqrt.toString()),
        st.collectFeeMode
      )
      .toString()
  );
  const needA = BigInt(
    cpAmm.pkg
      .getAmountAFromLiquidityDelta(
        new BN(postSqrt.toString()),
        new BN(cpAmm.pkg.MAX_SQRT_PRICE.toString()),
        new BN(delta.toString()),
        1, // Rounding.Up
        st.collectFeeMode
      )
      .toString()
  );

  // Conservative book-ratio bound on the FAIR the buy half must return.
  const rawOut = fairReserve > 0n && solReserve > 0n
    ? (fairReserve * buyPart) / (solReserve + buyPart)
    : 0n;
  const minFairOut = (rawOut * (10000n - TOL_BPS)) / 10000n;

  return {
    solAmount,
    buyPart,
    keepPart,
    liquidityDelta: delta,
    tokenAMax: (needA * 105n) / 100n, // B1: 5% headroom (was 2%)
    tokenBMax: (keepPart * 105n) / 100n,
    minFairOut,
    fairReserve,
    solReserve,
  };
}

/**
 * Submit one top-up. `payer` and `distributor` are the same key: the on-chain gate
 * (`address = config.distributor`) means only the distributor can spend the buffer.
 */
export async function submitAddLiquidity({ conn, flp, amm, cpAmmPkg, payer, config, fairMint, fairPool, plan }) {
  const st = await amm.fetchPoolState(fairPool);
  const nft = Keypair.generate(); // DAMM v2 CreatePosition creates + initializes this mint itself
  const CP_AMM = cpAmmPkg.PROGRAM_ID ?? new PublicKey('cpamdpZCGKUy5JxQXB4dcpGPiikHawvSWAd6mEn1sGG');
  const position =
    typeof cpAmmPkg.derivePositionAddress === 'function'
      ? cpAmmPkg.derivePositionAddress(nft.publicKey)
      : PublicKey.findProgramAddressSync([Buffer.from('position'), nft.publicKey.toBuffer()], CP_AMM)[0];
  // DAMM v2 holds the position NFT in a program-derived token account, NOT an ATA.
  const positionNftAccount =
    typeof cpAmmPkg.derivePositionNftAccount === 'function'
      ? cpAmmPkg.derivePositionNftAccount(nft.publicKey)
      : PublicKey.findProgramAddressSync([Buffer.from('position_nft_account'), nft.publicKey.toBuffer()], CP_AMM)[0];
  const WSOL = new PublicKey('So11111111111111111111111111111111111111112');
  const wsolAta = getAssociatedTokenAddressSync(WSOL, config, true, TOKEN_PROGRAM_ID);
  const pairAta = getAssociatedTokenAddressSync(fairMint, config, true, TOKEN_2022_PROGRAM_ID);
  const { createAssociatedTokenAccountIdempotentInstruction } = await import('@solana/spl-token');

  const b = flp.methods
    .autoAddLiquidity(
      new BN(plan.solAmount.toString()),
      new BN(plan.liquidityDelta.toString()),
      new BN(plan.tokenAMax.toString()),
      new BN(plan.tokenBMax.toString()),
      new BN(plan.minFairOut.toString())
    )
    .preInstructions([
      createAssociatedTokenAccountIdempotentInstruction(payer.publicKey, wsolAta, config, WSOL, TOKEN_PROGRAM_ID),
      createAssociatedTokenAccountIdempotentInstruction(payer.publicKey, pairAta, config, fairMint, TOKEN_2022_PROGRAM_ID),
    ])
    .accounts({
      payer: payer.publicKey,
      distributor: payer.publicKey,
      config,
      fairMint,
      wsolMint: WSOL,
      pool: fairPool,
      dammPoolAuthority: cpAmmPkg.derivePoolAuthority(),
      dammEventAuthority: PublicKey.findProgramAddressSync([Buffer.from('__event_authority')], CP_AMM)[0],
      dammProgram: CP_AMM,
      position,
      positionNftMint: nft.publicKey,
      positionNftAccount,
      tokenAVault: st.tokenAVault,
      tokenBVault: st.tokenBVault,
      wsolAta,
      pairAta,
      liqVault: PublicKey.findProgramAddressSync([Buffer.from('liq_vault')], flp.programId)[0],
      liqPairAta: getAssociatedTokenAddressSync(
        fairMint,
        PublicKey.findProgramAddressSync([Buffer.from('liq_vault')], flp.programId)[0],
        true,
        TOKEN_2022_PROGRAM_ID
      ),
      solBuffer: PublicKey.findProgramAddressSync([Buffer.from('sol_buffer')], flp.programId)[0],
      fairTokenProgram: TOKEN_2022_PROGRAM_ID,
      wsolTokenProgram: TOKEN_PROGRAM_ID,
      nftTokenProgram: TOKEN_2022_PROGRAM_ID,
      associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID,
      systemProgram: SYSTEM,
    })
    .signers([nft]);
  return rpcPoll(conn, b, payer, [nft]);
}

/**
 * B2: once the 500M FAIR add-to-pool cap is reached, `auto_add_liquidity` reverts
 * (CapReached). The bucket's leftover SOL / FAIR must still have an exit, so the keeper
 * calls `sweep_liquidity`: SOL → dividend_vault, FAIR → ops wallet ATA. Distributor-gated.
 */
export async function submitSweep({ conn, flp, payer, config, fairMint, opsDest }) {
  const liqVault = PublicKey.findProgramAddressSync([Buffer.from('liq_vault')], flp.programId)[0];
  const opsAta = getAssociatedTokenAddressSync(fairMint, opsDest, true, TOKEN_2022_PROGRAM_ID);
  if (!(await conn.getAccountInfo(opsAta))) {
    const { createAssociatedTokenAccountIdempotentInstruction } = await import('@solana/spl-token');
    const tx = new Transaction().add(
      createAssociatedTokenAccountIdempotentInstruction(payer.publicKey, opsAta, opsDest, fairMint, TOKEN_2022_PROGRAM_ID)
    );
    await conn.sendTransaction(tx, [payer]);
  }
  const b2 = flp.methods
    .sweepLiquidity()
    .accounts({
      payer: payer.publicKey,
      distributor: payer.publicKey,
      config,
      fairMint,
      liqVault,
      liqPairAta: getAssociatedTokenAddressSync(fairMint, liqVault, true, TOKEN_2022_PROGRAM_ID),
      pairAta: getAssociatedTokenAddressSync(fairMint, config, true, TOKEN_2022_PROGRAM_ID),
      dividendVault: PublicKey.findProgramAddressSync([Buffer.from('dividend_vault')], flp.programId)[0],
      opsDest,
      opsAta,
      fairTokenProgram: TOKEN_2022_PROGRAM_ID,
    });
  return rpcPoll(conn, b2, payer);
}
