use anchor_lang::prelude::*;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use anchor_lang::solana_program::{program::invoke_signed, pubkey, system_instruction};
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token_interface::{self, Burn, Mint, TokenAccount, TokenInterface};
use solana_keccak_hasher::hashv;

declare_id!("CcCALrx4pQTRBLAjssUXYrDV65qiyU7kZFLyJm7HGkdC");

/// The DAMM SDK builds `solana_instruction::Instruction`; convert into the exact
/// `anchor_lang::solana_program::instruction::Instruction` anchor passes to `invoke_signed`,
/// so we never rely on both crates resolving to the same version.
///
/// The SDK's generated `instruction()` ignores its own `program` field: it hard-codes
/// `program_id = CP_AMM_ID`, and when `referral_token_account` is `None` it inserts `CP_AMM_ID`
/// as a placeholder account meta. Retarget both at the AMM program actually pinned in
/// `config.cp_amm_program` (identical on mainnet, a mock under the `dev-amm` build), otherwise
/// the CPI points at an account that is not in the transaction and the runtime fails
/// with "Instruction references an unknown account".
macro_rules! conv_ix {
    ($ix:expr, $amm:expr) => {{
        let __amm: Pubkey = $amm;
        let mut __ix = Instruction {
            program_id: Pubkey::new_from_array($ix.program_id.to_bytes()),
            accounts: $ix
                .accounts
                .iter()
                .map(|m| AccountMeta {
                    pubkey: Pubkey::new_from_array(m.pubkey.to_bytes()),
                    is_signer: m.is_signer,
                    is_writable: m.is_writable,
                })
                .collect(),
            data: $ix.data.clone(),
        };
        if __ix.program_id == CP_AMM_PROGRAM_ID {
            __ix.program_id = __amm;
        }
        for __m in __ix.accounts.iter_mut() {
            if __m.pubkey == CP_AMM_PROGRAM_ID {
                __m.pubkey = __amm;
            }
        }
        __ix
    }};
}

/// 40 / 30 / 20 / 10 of the FAIR tax, in basis points.
pub const BPS_BURN: u64 = 4000;
pub const BPS_DIVIDEND: u64 = 3000;
pub const BPS_LIQUIDITY: u64 = 2000;
/// Of the 20% liquidity slice: half is sold for SOL into the vault, half stays as the
/// token side of the next top-up.
pub const LIQUIDITY_VAULT_SIDE: u64 = 5000; // 50% of the slice, in bps of the slice
/// On-chain guard rails for `auto_add_liquidity`. The distributor is a hot key (D1=a), so
/// the loss ceiling after a key leak must live in the program, not in the keeper script:
/// a per-call SOL cap, a slot cooldown between top-ups, and a realised-slippage band
/// measured against the pool's own constant-product reference (full-range positions).
pub const LIQ_TOPUP_MAX_LAMPORTS: u64 = 20 * 1_000_000_000;
pub const LIQ_TOPUP_COOLDOWN_SLOTS: u64 = 1500;
pub const LIQ_MAX_SLIPPAGE_BPS: u64 = 300;

/// DBC (Meteora Dynamic Bonding Curve) — the bonding-curve program every launched token
/// trades on before migration. Fees on it are collected per swap, from the quote side only
/// (`collectFeeMode = QuoteToken`), so the whole revenue stream is plain SOL.
pub const DBC_PROGRAM: Pubkey = pubkey!("dbcij3LWUppWqq96dh6gJWwBifmcGfLSB5D4DuSMaqN");
/// The single pool authority the DBC program expects on every curve instruction.
pub const DBC_POOL_AUTHORITY: Pubkey = pubkey!("FhVo3mqL8PW5pH5U2CN4XE33DokiyZnUwuGpH2hmHLuM");
/// Canonical DAMM v2 customizable migration config and WSOL mint. Sub-token pools are
/// accepted only at the PDA derived from this config and the ordered mint pair.
pub const DAMM_MIGRATION_CONFIG: Pubkey = pubkey!("A8gMrEPJkacWkcb3DGwtJwTe16HktSEfvwtuDh2MCtck");
pub const WSOL_MINT: Pubkey = pubkey!("So11111111111111111111111111111111111111112");
/// `claim_trading_fee` discriminator: collects the feeClaimer / creator share of a curve's
/// trading fee. The Meteora protocol's own 20% never lands here.
pub const DBC_CLAIM_TRADING_FEE_DISC: [u8; 8] = [8, 236, 89, 49, 152, 125, 177, 81];
/// `claim_creator_trading_fee`: the creator's share. `creatorTradingFeePercentage = 100`
/// makes the creator the whole non-protocol slice, so this — not the partner path — is
/// where the protocol's fee actually accrues.
pub const DBC_CLAIM_CREATOR_TRADING_FEE_DISC: [u8; 8] = [82, 220, 250, 189, 3, 85, 107, 45];

#[program]
pub mod flp_treasury {
    use super::*;

    /// One-time setup. Nothing here is mutable afterwards: every ratio is a `const`.
    pub fn initialize_config(
        ctx: Context<InitializeConfig>,
        fair_mint: Pubkey,
        distributor: Pubkey,
        cp_amm_program: Pubkey,
        fair_pool: Pubkey,
        dev_beneficiary: Pubkey,
        dev_vest_start: i64,
        dev_vest_total: u64,
        ops_dest: Pubkey,
        launch_dbc_config: Pubkey,
        dividend_authority: Pubkey,
    ) -> Result<()> {
        // One-shot setup, so the caller has to be honest: reject a default/aliased mint,
        // a default distributor and any AMM other than the canonical DAMM v2 program.
        require!(fair_mint != Pubkey::default(), FlpError::BadConfig);
        require!(distributor != Pubkey::default(), FlpError::BadConfig);
        require!(fair_pool != Pubkey::default(), FlpError::BadConfig);
        require!(fair_pool != fair_mint, FlpError::BadConfig);
        require!(fair_mint != distributor, FlpError::BadConfig);
        // The dev allocation is a one-time commitment: the destination can never be changed,
        // so a placeholder would burn the 5% forever. `dev_vest_start` must be a real
        // timestamp (0 would make every release land in the 1970s and unlock instantly).
        require!(dev_beneficiary != Pubkey::default(), FlpError::BadConfig);
        require!(dev_vest_start > 0, FlpError::BadConfig);
        require!(dev_vest_total > 0, FlpError::BadConfig);
        require!(ops_dest != Pubkey::default(), FlpError::BadConfig);
        require!(launch_dbc_config != Pubkey::default(), FlpError::BadConfig);
        require!(dividend_authority != Pubkey::default(), FlpError::BadConfig);
        // A hostile caller must not point the treasury at a fake AMM. The `dev-amm`
        // feature relaxes this only for local mock deployments and is never on for a
        // deployable build.
        #[cfg(not(feature = "dev-amm"))]
        require_keys_eq!(cp_amm_program, CP_AMM_PROGRAM_ID, FlpError::BadConfig);

        let payer_key = ctx.accounts.payer.key();
        // One-shot setup with immutable results: only the program's current upgrade authority
        // may run it. Reading it from ProgramData (instead of a hard-coded constant) means the
        // exact same bytecode deploys to Devnet and Mainnet — mainnet just deploys under the
        // Ledger upgrade authority and inits with it, no code change and one verify covers both.
        let (pd_key, _) = Pubkey::find_program_address(
            &[crate::ID.as_ref()],
            &anchor_lang::solana_program::bpf_loader_upgradeable::ID,
        );
        require_keys_eq!(ctx.accounts.program_data.key(), pd_key, FlpError::Unauthorized);
        let pd_data = ctx.accounts.program_data.try_borrow_data()?;
        // ProgramData layout: u32 account_type | u64 slot | u8 option_tag | Pubkey authority(13..45)
        require!(pd_data.len() >= 13, FlpError::Unauthorized);
        let tag = pd_data[12];
        if tag == 1 {
            // 有升级权限（Devnet/主网）：只允许升级权限本人 init，防陌生人抢跑配错参数
            require!(pd_data.len() >= 45, FlpError::Unauthorized);
            let upgrade_authority = Pubkey::new_from_array(
                pd_data[13..45].try_into().map_err(|_| error!(FlpError::Unauthorized))?,
            );
            // 全零 default（本地预加载的 None 占位）永远无法签名，视同无升级权限
            if upgrade_authority != Pubkey::default() {
                require_keys_eq!(payer_key, upgrade_authority, FlpError::Unauthorized);
            }
        }
        // tag==0（authority=None：本地 immutable 预加载）：退化为 config PDA 单次 init 门。
        // 主网风险（先 renounce 后 init 被抢跑）靠运行顺序消解：④ runbook 强制"先 init 再 renounce"，
        // 且 init 前断言 upgrade authority 非 None（见审计 A18）。本地回归依赖 tag==0 预加载，故保留。
        require!(tag == 0 || tag == 1, FlpError::Unauthorized);
        // 租金常量按主网值硬编码；用 >= 而非 ==：常量必须覆盖链上实际租金（租金上调时
        // init 直接失败，fail-closed），但允许租金更便宜的集群（devnet）超额出资——
        // 超额部分在关账户时全额退回，不会错分。主网两值相等，行为不变。
        let rent = anchor_lang::solana_program::rent::Rent::get()?;
        require!(RENT_MIN_LAMPORTS >= rent.minimum_balance(0), FlpError::BadConfig);
        require!(WSOL_ATA_RENT >= rent.minimum_balance(165), FlpError::BadConfig);
        // Fool-proof the one irreversible number: the dev allocation must be exactly 5% of the
        // mint's live supply (supply / 20), so a mis-scaled mainnet init can never land.
        require!(
            dev_vest_total == ctx.accounts.fair_mint_acc.supply / 20,
            FlpError::BadConfig
        );
        // The three vaults are plain lamport accounts owned by this program — create them
        // here so they exist from day one.
        for (info, seeds) in [
            (
                ctx.accounts.dividend_vault.to_account_info(),
                &[DIVIDEND_VAULT_SEED, &[ctx.bumps.dividend_vault]][..],
            ),
            (
                ctx.accounts.ops_vault.to_account_info(),
                &[OPS_VAULT_SEED, &[ctx.bumps.ops_vault]][..],
            ),
            (
                ctx.accounts.liq_vault.to_account_info(),
                &[LIQ_VAULT_SEED, &[ctx.bumps.liq_vault]][..],
            ),
            // The FAIR dev allocation lives in its own PDA from genesis; creating it here
            // guarantees the account exists before any launch routes 5% into it.
            (
                ctx.accounts.dev_vault.to_account_info(),
                &[DEV_VAULT_SEED, &[ctx.bumps.dev_vault]][..],
            ),
        ] {
            // Anyone can pre-fund the PDA with 1 lamport, and `create_account` refuses a
            // non-zero balance — which would make this instruction fail forever. Sweep the
            // stray lamports back to the payer first (allowed: the PDA is still system-owned
            // and carries no data).
            if info.lamports() > 0 {
                let sweep =
                    system_instruction::transfer(&info.key(), &payer_key, info.lamports());
                invoke_signed(
                    &sweep,
                    &[
                        info.clone(),
                        ctx.accounts.payer.to_account_info(),
                        ctx.accounts.system_program.to_account_info(),
                    ],
                    &[seeds],
                )?;
            }
            let ix = system_instruction::create_account(
                &payer_key,
                info.key,
                RENT_MIN_LAMPORTS,
                0,
                ctx.program_id,
            );
            invoke_signed(
                &ix,
                &[
                    ctx.accounts.payer.to_account_info(),
                    info.clone(),
                    ctx.accounts.system_program.to_account_info(),
                ],
                &[seeds],
            )?;
        }
        // A system-owned buffer lets the program move SOL out of its own vaults with a
        // plain system transfer (a program-owned vault cannot be a system payer).
        if ctx.accounts.sol_buffer.lamports() > 0 {
            let sweep = system_instruction::transfer(
                &ctx.accounts.sol_buffer.key(),
                &payer_key,
                ctx.accounts.sol_buffer.lamports(),
            );
            invoke_signed(
                &sweep,
                &[
                    ctx.accounts.sol_buffer.to_account_info(),
                    ctx.accounts.payer.to_account_info(),
                    ctx.accounts.system_program.to_account_info(),
                ],
                &[&[SOL_BUFFER_SEED, &[ctx.bumps.sol_buffer]]],
            )?;
        }
        invoke_signed(
            &system_instruction::create_account(
                &payer_key,
                ctx.accounts.sol_buffer.key,
                RENT_MIN_LAMPORTS,
                0,
                &anchor_lang::system_program::ID,
            ),
            &[
                ctx.accounts.payer.to_account_info(),
                ctx.accounts.sol_buffer.to_account_info(),
                ctx.accounts.system_program.to_account_info(),
            ],
            &[&[SOL_BUFFER_SEED, &[ctx.bumps.sol_buffer]]],
        )?;

        let config = &mut ctx.accounts.config;
        config.fair_mint = fair_mint;
        config.distributor = distributor;
        config.cp_amm_program = cp_amm_program;
        config.fair_pool = fair_pool;
        config.dividend_vault_bump = ctx.bumps.dividend_vault;
        config.ops_vault_bump = ctx.bumps.ops_vault;
        config.liq_vault_bump = ctx.bumps.liq_vault;
        config.dividend_round = 0;
        config.total_dividends = 0;
        config.total_burned = 0;
        config.dividend_outstanding = 0;
        config.dev_beneficiary = dev_beneficiary;
        config.dev_vest_start = dev_vest_start;
        config.dev_vest_total = dev_vest_total;
        config.dev_vest_claimed = 0;
        config.ops_dest = ops_dest;
        config.dbc_config = Pubkey::default();
        config.dbc_pool = Pubkey::default();
        config.launch_dbc_config = launch_dbc_config;
        ctx.accounts.dividend_auth.set_inner(DividendAuth {
            authority: dividend_authority,
            bump: ctx.bumps.dividend_auth,
        });
        // Defaults are the mainnet 20 SOL floors; the distributor lowers them on Devnet
        // via the two setter instructions right after init.
        config.liq_topup_threshold = LIQ_TOPUP_THRESHOLD_LAMPORTS;
        config.dividend_threshold = DIVIDEND_THRESHOLD_LAMPORTS;
        Ok(())
    }

    /// Record each launched mint once. The raised amount is read from the already pinned
    /// DBC pool, never supplied by the keeper, and the receipt PDA prevents double counting.
    pub fn record_launch(ctx: Context<RecordLaunch>) -> Result<()> {
        let pool_data = ctx.accounts.dbc_pool.try_borrow_data()?;
        // PoolState: volatility_tracker(64), then config/creator/base_mint/base_vault/
        // quote_vault (5*32), base_reserve(u64), quote_reserve(u64). Including the
        // 8-byte account discriminator: 8 + 64 + 5*32 + 8 = 240.
        let raised_lamports = read_u64le(&pool_data, DBC_POOL_QUOTE_RESERVE_OFFSET)?;
        drop(pool_data);
        ctx.accounts.launch_receipt.set_inner(LaunchReceipt {
            mint: ctx.accounts.mint.key(),
            bump: ctx.bumps.launch_receipt,
        });
        let stats = &mut ctx.accounts.stats;
        stats.total_launched = stats
            .total_launched
            .checked_add(1)
            .ok_or(FlpError::MathOverflow)?;
        stats.total_raised_lamports = stats
            .total_raised_lamports
            .checked_add(raised_lamports)
            .ok_or(FlpError::MathOverflow)?;
        Ok(())
    }

    /// Idempotent no-op for legacy clients: the stats account is already created by
    /// `initialize_config`, so this never re-initialises the same PDA (which used to fail).
    pub fn init_stats(_ctx: Context<InitStats>) -> Result<()> {
        Ok(())
    }
    /// Keeper posts a merkle root for a dividend round. Leaf =
    /// keccak(round_le || recipient || amount_le).
    pub fn post_dividend_root(ctx: Context<PostDividendRoot>, root: [u8; 32], amount: u64) -> Result<()> {
        let config = &mut ctx.accounts.config;
        require!(amount > 0, FlpError::NothingToSplit);
        // A3: a single round is bounded to 20–200 SOL on mainnet — the adjustable floor
        // (`dividend_threshold`, checked below) and this hard 200 SOL ceiling.
        require!(amount <= DIVIDEND_MAX_LAMPORTS, FlpError::BadConfig);

        let vault_lamports = ctx.accounts.dividend_vault.to_account_info().lamports();
        // Unclaimed shares from earlier rounds stay in the vault, so a new round must not
        // promise them again: trace everything already promised but not yet claimed.
        let required_vault = amount
            .checked_add(config.dividend_outstanding)
            .ok_or(FlpError::MathOverflow)?;
        require!(vault_lamports >= required_vault, FlpError::InsufficientVault);
        // The threshold is a floor, not a schedule: nobody can post a round early just to
        // grab the snapshot.
        require!(
            vault_lamports >= config.dividend_threshold,
            FlpError::BelowDividendThreshold
        );

        let round = config.dividend_round;
        let round_state = &mut ctx.accounts.round_state;
        round_state.round = round;
        round_state.root = root;
        round_state.amount = amount;
        round_state.claimed = 0;
        round_state.created_at = Clock::get()?.unix_timestamp;

        config.dividend_round = round.checked_add(1).ok_or(FlpError::MathOverflow)?;
        config.dividend_outstanding = config
            .dividend_outstanding
            .checked_add(amount)
            .ok_or(FlpError::MathOverflow)?;
        Ok(())
    }

    /// Holder pulls their share with a merkle proof. Unclaimed shares stay in the vault and
    /// roll into the next round; the record PDA prevents a second claim.
    pub fn claim_dividend(ctx: Context<ClaimDividend>, amount: u64, proof: Vec<[u8; 32]>) -> Result<()> {
        let round_state = &mut ctx.accounts.round_state;
        let already = round_state
            .claimed
            .checked_add(amount)
            .ok_or(FlpError::MathOverflow)?;
        require!(already <= round_state.amount, FlpError::RoundExhausted);

        let leaf = dividend_leaf(round_state.round, ctx.accounts.claimant.key(), amount);
        require!(verify_proof(&proof, round_state.root, leaf), FlpError::BadProof);
        ctx.accounts.claim_record.round = round_state.round;
        ctx.accounts.claim_record.claimant = ctx.accounts.claimant.key();
        ctx.accounts.claim_record.claimed = amount;

        // Direct lamport move: the vault is owned by this program, so a System CPI cannot
        // debit it. Same-endpoint credit to the claimant is always allowed.
        let vault_lamports = ctx.accounts.dividend_vault.to_account_info().lamports();
        require!(
            vault_lamports >= amount + RENT_MIN_LAMPORTS,
            FlpError::InsufficientVault
        );
        **ctx
            .accounts
            .dividend_vault
            .to_account_info()
            .try_borrow_mut_lamports()? -= amount;
        **ctx
            .accounts
            .claimant
            .to_account_info()
            .try_borrow_mut_lamports()? += amount;

        round_state.claimed = already;
        let config = &mut ctx.accounts.config;
        config.total_dividends = config
            .total_dividends
            .checked_add(amount)
            .ok_or(FlpError::MathOverflow)?;
        config.dividend_outstanding = config
            .dividend_outstanding
            .checked_sub(amount)
            .ok_or(FlpError::MathOverflow)?;
        Ok(())
    }

    /// PDA (holder of the position NFT) claims the pool's 0.4% LP share (0.5% pool fee,
    /// Meteora keeps 20%): WSOL is closed straight
    /// into the liquidity vault, the token side joins the pair reserve for the next top-up.
    pub fn claim_pool_fee(ctx: Context<ClaimPoolFee>) -> Result<()> {
        let signer: &[&[u8]] = &[CONFIG_SEED, &[ctx.bumps.config]];
        // A previous claim closes the WSOL account; recreate it so this instruction is
        // repeatable instead of a one-shot.
        if ctx.accounts.wsol_ata.to_account_info().owner == &anchor_lang::system_program::ID {
            anchor_spl::associated_token::create_idempotent(CpiContext::new_with_signer(
                ctx.accounts.associated_token_program.to_account_info(),
                anchor_spl::associated_token::Create {
                    payer: ctx.accounts.payer.to_account_info(),
                    associated_token: ctx.accounts.wsol_ata.to_account_info(),
                    authority: ctx.accounts.config.to_account_info(),
                    mint: ctx.accounts.wsol_mint.to_account_info(),
                    system_program: ctx.accounts.system_program.to_account_info(),
                    token_program: ctx.accounts.wsol_token_program.to_account_info(),
                },
                &[signer],
            ))?;
        }
        let claim_ix = meteora_damm_rust_sdk::instructions::ClaimPositionFee {
            pool_authority: ctx.accounts.damm_pool_authority.key(),
            pool: ctx.accounts.pool.key(),
            position: ctx.accounts.position.key(),
            token_a_account: ctx.accounts.pair_ata.to_account_info().key(),
            token_b_account: ctx.accounts.wsol_ata.to_account_info().key(),
            token_a_vault: ctx.accounts.token_a_vault.key(),
            token_b_vault: ctx.accounts.token_b_vault.key(),
            token_a_mint: ctx.accounts.fair_mint.key(),
            token_b_mint: ctx.accounts.wsol_mint.key(),
            position_nft_account: ctx.accounts.position_nft_account.key(),
            owner: ctx.accounts.config.to_account_info().key(),
            token_a_program: ctx.accounts.fair_token_program.key(),
            token_b_program: ctx.accounts.wsol_token_program.key(),
            event_authority: ctx.accounts.damm_event_authority.key(),
            program: ctx.accounts.damm_program.key(),
        }
        .instruction();

        anchor_lang::solana_program::program::invoke_signed(
            &conv_ix!(claim_ix, ctx.accounts.damm_program.key()),
            &[
                ctx.accounts.config.to_account_info(),
                ctx.accounts.damm_pool_authority.to_account_info(),
                ctx.accounts.pool.to_account_info(),
                ctx.accounts.position.to_account_info(),
                ctx.accounts.pair_ata.to_account_info(),
                ctx.accounts.wsol_ata.to_account_info(),
                ctx.accounts.token_a_vault.to_account_info(),
                ctx.accounts.token_b_vault.to_account_info(),
                ctx.accounts.fair_mint.to_account_info(),
                ctx.accounts.wsol_mint.to_account_info(),
                ctx.accounts.position_nft_account.to_account_info(),
                ctx.accounts.fair_token_program.to_account_info(),
                ctx.accounts.wsol_token_program.to_account_info(),
                ctx.accounts.damm_event_authority.to_account_info(),
                ctx.accounts.damm_program.to_account_info(),
            ],
            &[signer],
        )?;

        token_interface::close_account(CpiContext::new_with_signer(
            ctx.accounts.wsol_token_program.to_account_info(),
            token_interface::CloseAccount {
                account: ctx.accounts.wsol_ata.to_account_info(),
                destination: ctx.accounts.sol_buffer.to_account_info(),
                authority: ctx.accounts.config.to_account_info(),
            },
            &[signer],
        ))?;
        Ok(())
    }

    /// Claim a launched token's DAMM v2 pool fee — the 80% the permanently locked position
    /// earns after migration, the exact counterpart of `claim_pool_fee` on the mother coin.
    /// The position owner is that token's `token_config` PDA, so it signs; the pool address
    /// comes from `token_config.pool`, never from the caller, and SOL lands in `sol_buffer`
    /// only to be split 85 / 10 / 5 immediately. Permissionless: any payer may push it.
    pub fn claim_token_pool_fee(ctx: Context<ClaimTokenPoolFee>) -> Result<()> {
        let tc = &ctx.accounts.token_config;
        require!(tc.pool != Pubkey::default(), FlpError::BadConfig);
        require_keys_eq!(tc.pool, ctx.accounts.pool.key(), FlpError::BadConfig);
        require_keys_eq!(tc.creator, ctx.accounts.creator_wallet.key(), FlpError::BadConfig);

        let bump = tc.bump;
        let mint_key = ctx.accounts.token_mint.key();
        let seeds: &[&[u8]] = &[TOKEN_CFG_SEED, mint_key.as_ref(), &[bump]];
        let before = ctx.accounts.sol_buffer.lamports();

        if ctx.accounts.wsol_ata.to_account_info().owner == &anchor_lang::system_program::ID {
            anchor_spl::associated_token::create_idempotent(CpiContext::new_with_signer(
                ctx.accounts.associated_token_program.to_account_info(),
                anchor_spl::associated_token::Create {
                    payer: ctx.accounts.payer.to_account_info(),
                    associated_token: ctx.accounts.wsol_ata.to_account_info(),
                    authority: ctx.accounts.token_config.to_account_info(),
                    mint: ctx.accounts.wsol_mint.to_account_info(),
                    system_program: ctx.accounts.system_program.to_account_info(),
                    token_program: ctx.accounts.wsol_token_program.to_account_info(),
                },
                &[seeds],
            ))?;
        }

        let claim_ix = meteora_damm_rust_sdk::instructions::ClaimPositionFee {
            pool_authority: ctx.accounts.damm_pool_authority.key(),
            pool: ctx.accounts.pool.key(),
            position: ctx.accounts.position.key(),
            token_a_account: ctx.accounts.pair_ata.to_account_info().key(),
            token_b_account: ctx.accounts.wsol_ata.to_account_info().key(),
            token_a_vault: ctx.accounts.token_a_vault.key(),
            token_b_vault: ctx.accounts.token_b_vault.key(),
            token_a_mint: ctx.accounts.token_mint.key(),
            token_b_mint: ctx.accounts.wsol_mint.key(),
            position_nft_account: ctx.accounts.position_nft_account.key(),
            owner: ctx.accounts.token_config.to_account_info().key(),
            token_a_program: ctx.accounts.token_program.key(),
            token_b_program: ctx.accounts.wsol_token_program.key(),
            event_authority: ctx.accounts.damm_event_authority.key(),
            program: ctx.accounts.damm_program.key(),
        }
        .instruction();

        anchor_lang::solana_program::program::invoke_signed(
            &conv_ix!(claim_ix, ctx.accounts.damm_program.key()),
            &[
                ctx.accounts.token_config.to_account_info(),
                ctx.accounts.damm_pool_authority.to_account_info(),
                ctx.accounts.pool.to_account_info(),
                ctx.accounts.position.to_account_info(),
                ctx.accounts.pair_ata.to_account_info(),
                ctx.accounts.wsol_ata.to_account_info(),
                ctx.accounts.token_a_vault.to_account_info(),
                ctx.accounts.token_b_vault.to_account_info(),
                ctx.accounts.token_mint.to_account_info(),
                ctx.accounts.wsol_mint.to_account_info(),
                ctx.accounts.position_nft_account.to_account_info(),
                ctx.accounts.token_program.to_account_info(),
                ctx.accounts.wsol_token_program.to_account_info(),
                ctx.accounts.damm_event_authority.to_account_info(),
                ctx.accounts.damm_program.to_account_info(),
            ],
            &[seeds],
        )?;

        token_interface::close_account(CpiContext::new_with_signer(
            ctx.accounts.wsol_token_program.to_account_info(),
            token_interface::CloseAccount {
                account: ctx.accounts.wsol_ata.to_account_info(),
                destination: ctx.accounts.sol_buffer.to_account_info(),
                authority: ctx.accounts.token_config.to_account_info(),
            },
            &[seeds],
        ))?;

        // Split the same way as a curve fee: 85 / 10 / 5, and 5% goes to the FAIR
        // liquidity vault, never to operations.
        let gross = ctx
            .accounts
            .sol_buffer
            .lamports()
            .checked_sub(before)
            .ok_or(FlpError::MathOverflow)?;
        let fee = gross.saturating_sub(WSOL_ATA_RENT);
        require!(fee > 0, FlpError::NothingToSplit);

        let to_creator = ((fee as u128) * (8_500u128) / 10_000u128) as u64;
        let to_burn = ((fee as u128) * (1_000u128) / 10_000u128) as u64;
        let to_liq = fee
            .checked_sub(to_creator + to_burn)
            .ok_or(FlpError::MathOverflow)?;

        let sol_signer: &[&[u8]] = &[SOL_BUFFER_SEED, &[ctx.bumps.sol_buffer]];
        let creator_dest = if let Some(fr) = &ctx.accounts.fee_route {
            let fd = ctx.accounts.fee_dest.as_ref().ok_or(FlpError::BadConfig)?;
            require_keys_eq!(fd.key(), fr.dest, FlpError::BadConfig);
            fd.to_account_info()
        } else if ctx.accounts.token_config.tax_dest == 1 {
            ctx.accounts.liq_vault.to_account_info()
        } else {
            ctx.accounts.creator_wallet.to_account_info()
        };
        let dests: [(anchor_lang::prelude::AccountInfo, u64); 3] = [
            (creator_dest, to_creator),
            (ctx.accounts.buyback_buffer.to_account_info(), to_burn),
            (ctx.accounts.liq_vault.to_account_info(), to_liq),
        ];
        for (dest, amount) in dests {
            if amount == 0 {
                continue;
            }
            let cur = dest.lamports();
            let total = if cur < RENT_MIN_LAMPORTS {
                amount
                    .checked_add(RENT_MIN_LAMPORTS - cur)
                    .ok_or(FlpError::MathOverflow)?
            } else {
                amount
            };
            let pay = system_instruction::transfer(&ctx.accounts.sol_buffer.key(), dest.key, total);
            invoke_signed(
                &pay,
                &[
                    ctx.accounts.sol_buffer.to_account_info(),
                    dest,
                    ctx.accounts.system_program.to_account_info(),
                ],
                &[sol_signer],
            )?;
        }
        Ok(())
    }

    /// Top up the pool once the liquidity vault has enough SOL: wrap the SOL, mint a fresh
    /// position, add liquidity with the retained FAIR, then permanently lock that liquidity.
    /// The position NFT is minted straight to the config PDA, so nobody — not even the
    /// operator — can ever withdraw it.
    pub fn auto_add_liquidity<'info>(
        ctx: Context<'_, '_, '_, 'info, AutoAddLiquidity<'info>>,
        sol_amount: u64,
        liquidity_delta: u128,
        token_a_max: u64,
        token_b_max: u64,
        min_fair_out: u64,
    ) -> Result<()> {
        require!(liquidity_delta > 0 && sol_amount > 0, FlpError::NothingToSplit);
        // D1(a) guard rails: the distributor hot key may fire this instruction, but the
        // program itself caps the size, the rate and the realised slippage of every call.
        require!(sol_amount <= LIQ_TOPUP_MAX_LAMPORTS, FlpError::TopupCapExceeded);
        require!(min_fair_out > 0, FlpError::SlippageExceeded);
        let slot = ctx.accounts.clock.slot;
        if ctx.accounts.liq_guard.last_slot != 0 {
            require!(
                slot >= ctx.accounts.liq_guard.last_slot + LIQ_TOPUP_COOLDOWN_SLOTS,
                FlpError::TopupCooldown
            );
        }
        ctx.accounts.liq_guard.last_slot = slot;
        ctx.accounts.liq_guard.bump = ctx.bumps.liq_guard;
        let required_buffer = ctx
            .accounts
            .config
            .liq_topup_threshold
            .checked_add(sol_amount)
            .ok_or(FlpError::MathOverflow)?;
        require!(
            ctx.accounts.sol_buffer.lamports() >= required_buffer,
            FlpError::BelowLiqTopupThreshold
        );

        // 0. `split_fees` parks the token side of the liquidity slice in the liquidity
        //    vault's own ATA; merge it into the config-owned pair ATA before adding.
        if ctx.accounts.liq_pair_ata.amount > 0 {
            let bump_lv = [ctx.accounts.config.liq_vault_bump];
            token_interface::transfer_checked(
                CpiContext::new_with_signer(
                    ctx.accounts.fair_token_program.to_account_info(),
                    token_interface::TransferChecked {
                        from: ctx.accounts.liq_pair_ata.to_account_info(),
                        mint: ctx.accounts.fair_mint.to_account_info(),
                        to: ctx.accounts.pair_ata.to_account_info(),
                        authority: ctx.accounts.liq_vault.to_account_info(),
                    },
                    &[&[LIQ_VAULT_SEED, &bump_lv]],
                ),
                ctx.accounts.liq_pair_ata.amount,
                ctx.accounts.fair_mint.decimals,
            )?;
            ctx.accounts.pair_ata.reload()?;
        }
        // 0b. Drain of the liquidity vault's SOL into sol_buffer happens at the END of this
        //     instruction (after every CPI): CPIs refresh liq_vault's lamports from the runtime,
        //     so a direct rebalance done here would be clobbered and break balance conservation.
        // Half of the slice is spent buying FAIR, half is kept as SOL, so the top-up lands
        // as a FAIR + SOL pair. The 50/50 is a const; when it runs is decided off-chain.
        let buy_part = ((sol_amount as u128) * (LIQUIDITY_VAULT_SIDE as u128) / 10_000u128) as u64;
        let keep_part = sol_amount.checked_sub(buy_part).ok_or(FlpError::MathOverflow)?;
        require!(buy_part > 0 && keep_part > 0, FlpError::NothingToSplit);

        let signer: &[&[u8]] = &[CONFIG_SEED, &[ctx.bumps.config]];

        // 1. The WSOL ATA must already exist (client creates it with a rent-paying
        //    payer; the config PDA carries data so it cannot be a System payer).
        require!(
            ctx.accounts.wsol_ata.to_account_info().owner == ctx.accounts.wsol_token_program.key,
            FlpError::HarvestFailed
        );
        let _ = &ctx.accounts.associated_token_program;
        require!(
            ctx.accounts.sol_buffer.to_account_info().owner == &anchor_lang::system_program::ID,
            FlpError::HarvestFailed
        );

        // 1a. Wrap the buy half, then swap it into FAIR inside the same transaction, so no
        //     "bought but not yet added" state can exist on chain.
        anchor_lang::system_program::transfer(
            CpiContext::new_with_signer(
                ctx.accounts.system_program.to_account_info(),
                anchor_lang::system_program::Transfer {
                    from: ctx.accounts.sol_buffer.to_account_info(),
                    to: ctx.accounts.wsol_ata.to_account_info(),
                },
                &[&[SOL_BUFFER_SEED, &[ctx.bumps.sol_buffer]]],
            ),
            buy_part,
        )?;
        let sync_buy = spl_token_2022::instruction::sync_native(
            ctx.accounts.wsol_token_program.key,
            ctx.accounts.wsol_ata.to_account_info().key,
        )
        .map_err(|_| error!(FlpError::HarvestFailed))?;
        anchor_lang::solana_program::program::invoke(
            &sync_buy,
            &[
                ctx.accounts.wsol_ata.to_account_info(),
                ctx.accounts.wsol_token_program.to_account_info(),
            ],
        )?;

        // 1b. Buy FAIR with that half, straight into the config-owned pair ATA.
        let fair_before_buy = ctx.accounts.pair_ata.amount;
        let swap_ix = meteora_damm_rust_sdk::instructions::Swap {
            pool_authority: ctx.accounts.damm_pool_authority.key(),
            pool: ctx.accounts.pool.key(),
            input_token_account: ctx.accounts.wsol_ata.to_account_info().key(),
            output_token_account: ctx.accounts.pair_ata.to_account_info().key(),
            token_a_vault: ctx.accounts.token_a_vault.key(),
            token_b_vault: ctx.accounts.token_b_vault.key(),
            token_a_mint: ctx.accounts.fair_mint.key(),
            token_b_mint: ctx.accounts.wsol_mint.key(),
            payer: ctx.accounts.config.to_account_info().key(),
            token_a_program: ctx.accounts.fair_token_program.key(),
            token_b_program: ctx.accounts.wsol_token_program.key(),
            referral_token_account: None,
            event_authority: ctx.accounts.damm_event_authority.key(),
            program: ctx.accounts.damm_program.key(),
        }
        .instruction(meteora_damm_rust_sdk::instructions::SwapInstructionArgs {
            amount_in: buy_part,
            minimum_amount_out: min_fair_out,
        });
        anchor_lang::solana_program::program::invoke_signed(
            &conv_ix!(swap_ix, ctx.accounts.damm_program.key()),
            &[
                ctx.accounts.config.to_account_info(),
                ctx.accounts.damm_pool_authority.to_account_info(),
                ctx.accounts.pool.to_account_info(),
                ctx.accounts.wsol_ata.to_account_info(),
                ctx.accounts.pair_ata.to_account_info(),
                ctx.accounts.token_a_vault.to_account_info(),
                ctx.accounts.token_b_vault.to_account_info(),
                ctx.accounts.fair_mint.to_account_info(),
                ctx.accounts.wsol_mint.to_account_info(),
                ctx.accounts.fair_token_program.to_account_info(),
                ctx.accounts.wsol_token_program.to_account_info(),
                ctx.accounts.damm_event_authority.to_account_info(),
                ctx.accounts.damm_program.to_account_info(),
            ],
            &[signer],
        )?;
        ctx.accounts.pair_ata.reload()?;
        let bought = ctx
            .accounts
            .pair_ata
            .amount
            .checked_sub(fair_before_buy)
            .ok_or(FlpError::MathOverflow)?;
        require!(bought >= min_fair_out, FlpError::SlippageExceeded);
        // Realised-slippage band against the pool's own constant-product reference
        // (pre-swap vault reserves; every position in this pool is full-range). A leaked
        // distributor key cannot sandwich the buy half beyond LIQ_MAX_SLIPPAGE_BPS even
        // by passing min_fair_out = 1.
        let fair_reserve = read_u64le(&ctx.accounts.token_a_vault.try_borrow_data()?, 64)?;
        let sol_reserve = read_u64le(&ctx.accounts.token_b_vault.try_borrow_data()?, 64)?;
        require!(fair_reserve > 0 && sol_reserve > 0, FlpError::SlippageExceeded);
        let reference_out = (buy_part as u128)
            .checked_mul(fair_reserve as u128)
            .ok_or(FlpError::MathOverflow)?
            / (sol_reserve as u128);
        let floor_out = reference_out
            .checked_mul((10_000 - LIQ_MAX_SLIPPAGE_BPS) as u128)
            .ok_or(FlpError::MathOverflow)?
            / 10_000u128;
        require!((bought as u128) >= floor_out, FlpError::SlippageExceeded);

        // 1c. Check the FAIR side can cover the add, then wrap the pairing half.
        require!(
            ctx.accounts.pair_ata.amount >= token_a_max,
            FlpError::InsufficientVault
        );
        anchor_lang::system_program::transfer(
            CpiContext::new_with_signer(
                ctx.accounts.system_program.to_account_info(),
                anchor_lang::system_program::Transfer {
                    from: ctx.accounts.sol_buffer.to_account_info(),
                    to: ctx.accounts.wsol_ata.to_account_info(),
                },
                &[&[SOL_BUFFER_SEED, &[ctx.bumps.sol_buffer]]],
            ),
            keep_part,
        )?;
        let sync_keep = spl_token_2022::instruction::sync_native(
            ctx.accounts.wsol_token_program.key,
            ctx.accounts.wsol_ata.to_account_info().key,
        )
        .map_err(|_| error!(FlpError::HarvestFailed))?;
        anchor_lang::solana_program::program::invoke(
            &sync_keep,
            &[
                ctx.accounts.wsol_ata.to_account_info(),
                ctx.accounts.wsol_token_program.to_account_info(),
            ],
        )?;

        // 2. fresh position + its NFT, owner = config PDA.
        let create_pos_ix = meteora_damm_rust_sdk::instructions::CreatePosition {
            owner: ctx.accounts.config.to_account_info().key(),
            position_nft_mint: ctx.accounts.position_nft_mint.key(),
            position_nft_account: ctx.accounts.position_nft_account.to_account_info().key(),
            pool: ctx.accounts.pool.key(),
            position: ctx.accounts.position.key(),
            pool_authority: ctx.accounts.damm_pool_authority.key(),
            payer: ctx.accounts.payer.key(),
            token_program: ctx.accounts.nft_token_program.key(),
            system_program: anchor_lang::system_program::ID,
            event_authority: ctx.accounts.damm_event_authority.key(),
            program: ctx.accounts.damm_program.key(),
        }
        .instruction();
        anchor_lang::solana_program::program::invoke_signed(
            &conv_ix!(create_pos_ix, ctx.accounts.damm_program.key()),
            &[
                ctx.accounts.payer.to_account_info(),
                ctx.accounts.config.to_account_info(),
                ctx.accounts.position_nft_mint.to_account_info(),
                ctx.accounts.position_nft_account.to_account_info(),
                ctx.accounts.pool.to_account_info(),
                ctx.accounts.position.to_account_info(),
                ctx.accounts.damm_pool_authority.to_account_info(),
                ctx.accounts.nft_token_program.to_account_info(),
                ctx.accounts.system_program.to_account_info(),
                ctx.accounts.damm_event_authority.to_account_info(),
                ctx.accounts.damm_program.to_account_info(),
            ],
            &[signer],
        )?;

        // 3. add liquidity: FAIR from the pair reserve, WSOL from the wrapped top-up.
        let add_ix = meteora_damm_rust_sdk::instructions::AddLiquidity {
            pool: ctx.accounts.pool.key(),
            position: ctx.accounts.position.key(),
            token_a_account: ctx.accounts.pair_ata.to_account_info().key(),
            token_b_account: ctx.accounts.wsol_ata.to_account_info().key(),
            token_a_vault: ctx.accounts.token_a_vault.key(),
            token_b_vault: ctx.accounts.token_b_vault.key(),
            token_a_mint: ctx.accounts.fair_mint.key(),
            token_b_mint: ctx.accounts.wsol_mint.key(),
            position_nft_account: ctx.accounts.position_nft_account.to_account_info().key(),
            owner: ctx.accounts.config.to_account_info().key(),
            token_a_program: ctx.accounts.fair_token_program.key(),
            token_b_program: ctx.accounts.wsol_token_program.key(),
            event_authority: ctx.accounts.damm_event_authority.key(),
            program: ctx.accounts.damm_program.key(),
        }
        .instruction(meteora_damm_rust_sdk::instructions::AddLiquidityInstructionArgs {
            liquidity_delta: liquidity_delta as u128,
            token_a_amount_threshold: token_a_max,
            token_b_amount_threshold: token_b_max,
        });
        anchor_lang::solana_program::program::invoke_signed(
            &conv_ix!(add_ix, ctx.accounts.damm_program.key()),
            &[
                ctx.accounts.config.to_account_info(),
                ctx.accounts.pool.to_account_info(),
                ctx.accounts.position.to_account_info(),
                ctx.accounts.pair_ata.to_account_info(),
                ctx.accounts.wsol_ata.to_account_info(),
                ctx.accounts.token_a_vault.to_account_info(),
                ctx.accounts.token_b_vault.to_account_info(),
                ctx.accounts.fair_mint.to_account_info(),
                ctx.accounts.wsol_mint.to_account_info(),
                ctx.accounts.position_nft_account.to_account_info(),
                ctx.accounts.fair_token_program.to_account_info(),
                ctx.accounts.wsol_token_program.to_account_info(),
                ctx.accounts.damm_event_authority.to_account_info(),
                ctx.accounts.damm_program.to_account_info(),
            ],
            &[signer],
        )?;
        // 4. lock the whole thing, permanently.
        let lock_ix = meteora_damm_rust_sdk::instructions::PermanentLockPosition {
            pool: ctx.accounts.pool.key(),
            position: ctx.accounts.position.key(),
            position_nft_account: ctx.accounts.position_nft_account.to_account_info().key(),
            owner: ctx.accounts.config.to_account_info().key(),
            event_authority: ctx.accounts.damm_event_authority.key(),
            program: ctx.accounts.damm_program.key(),
        }
        .instruction(
            meteora_damm_rust_sdk::instructions::PermanentLockPositionInstructionArgs {
                permanent_lock_liquidity: liquidity_delta as u128,
            },
        );
        anchor_lang::solana_program::program::invoke_signed(
            &conv_ix!(lock_ix, ctx.accounts.damm_program.key()),
            &[
                ctx.accounts.config.to_account_info(),
                ctx.accounts.pool.to_account_info(),
                ctx.accounts.position.to_account_info(),
                ctx.accounts.position_nft_account.to_account_info(),
                ctx.accounts.damm_event_authority.to_account_info(),
                ctx.accounts.damm_program.to_account_info(),
            ],
            &[signer],
        )?;

        // 0b (deferred). Merge the liquidity vault's SOL into sol_buffer for the NEXT top-up.
        // liq_vault is program-owned so the debit is legal; sol_buffer is system-owned and only
        // receives (anchor-close style credit). Done after all CPIs so nothing refreshes it away.
        {
            let liq = ctx.accounts.liq_vault.to_account_info();
            let drain = liq.lamports().saturating_sub(RENT_MIN_LAMPORTS);
            if drain > 0 {
                **liq.try_borrow_mut_lamports()? -= drain;
                **ctx.accounts.sol_buffer.to_account_info().try_borrow_mut_lamports()? += drain;
            }
        }
        Ok(())
    }

    /// Register a launched token and permanently select where its 85% SOL fee leg goes:
    /// 0 = creator wallet, 1 = FAIR liquidity vault. Mainnet keeps the third (program
    /// FeeRoute) exit closed: `set_token_fee_route` remains the only way to pin a custom
    /// route, and it is distributor-gated. No transfer-tax fields remain: fees accrue
    /// only on DBC / DAMM quote-side swaps.
    pub fn init_token_config(ctx: Context<InitTokenConfig>, tax_dest: u8) -> Result<()> {
        require!(tax_dest <= 1, FlpError::BadTaxDest);
        let c = &mut ctx.accounts.token_config;
        c.mint = ctx.accounts.mint.key();
        c.creator = ctx.accounts.creator.key();
        c.tax_dest = tax_dest;
        c.pool = Pubkey::default();
        c.dbc_config = Pubkey::default();
        c.dbc_pool = Pubkey::default();
        c.bump = ctx.bumps.token_config;
        Ok(())
    }

    /// Pin a launched token's DBC bonding curve. One shot, distributor only. Both accounts
    /// must be owned by the real DBC program, and the curve's pool creator must already have
    /// been transferred to this token's `token_config` PDA — otherwise the claim can never
    /// be signed and this instruction would only pin a dead reference.
    pub fn set_token_curve(
        ctx: Context<SetTokenCurve>,
        dbc_config: Pubkey,
        dbc_pool: Pubkey,
    ) -> Result<()> {
        require_keys_eq!(
            ctx.accounts.authority.key(),
            ctx.accounts.config.distributor,
            FlpError::Unauthorized
        );
        require_keys_eq!(ctx.accounts.dbc_config.key(), dbc_config, FlpError::BadConfig);
        require_keys_eq!(ctx.accounts.dbc_pool.key(), dbc_pool, FlpError::BadConfig);
        require_keys_eq!(dbc_config, ctx.accounts.config.launch_dbc_config, FlpError::BadConfig);
        validate_dbc_curve(
            &ctx.accounts.dbc_config,
            &ctx.accounts.dbc_pool,
            &ctx.accounts.token_config.mint,
            &ctx.accounts.token_config.key(),
        )?;
        let tc = &mut ctx.accounts.token_config;
        require!(tc.dbc_pool == Pubkey::default(), FlpError::BadConfig);
        tc.dbc_config = dbc_config;
        tc.dbc_pool = dbc_pool;
        Ok(())
    }

    /// Pin the DAMM v2 pool that a launched token migrated into. One shot, distributor only.
    /// The pool only exists after the bonding curve fills and migrates, so it cannot be
    /// passed at registration time; before this call `token_config.pool` is `default`, which
    /// matches no real address and therefore blocks every bucket sale for that token.
    pub fn set_token_pool(ctx: Context<SetTokenPool>) -> Result<()> {
        require_keys_eq!(
            ctx.accounts.authority.key(),
            ctx.accounts.config.distributor,
            FlpError::Unauthorized
        );
        validate_damm_pool(
            &ctx.accounts.config,
            &ctx.accounts.token_config,
            &ctx.accounts.pool,
        )?;
        let tc = &mut ctx.accounts.token_config;
        require!(tc.pool == Pubkey::default(), FlpError::BadConfig);
        tc.pool = ctx.accounts.pool.key();
        Ok(())
    }

    /// Permissionless twin of `set_token_curve`. A user who launches a token on the site
    /// holds no distributor key, so the distributor-only setter would leave every
    /// `token_config` without a curve and nobody could ever claim the 85/10/5 split.
    ///
    /// This variant needs no signature at all: it re-derives the truth from the DBC pool
    /// account itself. Four facts must hold before anything is written —
    /// 1. the pool is owned by the DBC program,
    /// 2. it was built from the given DBC config,
    /// 3. its base mint is this token,
    /// 4. its pool creator is this token's `token_config` PDA.
    ///
    /// (4) is the load-bearing one: only that PDA can sign `claim_token_curve_fee`, so a
    /// pool whose creator is still a wallet can never pay this config, and binding it would
    /// only burn the one-shot slot. Rebinding is impossible, so the checks are strict.
    pub fn bind_token_curve(ctx: Context<BindTokenCurve>) -> Result<()> {
        require_keys_eq!(
            ctx.accounts.dbc_config.key(),
            ctx.accounts.config.launch_dbc_config,
            FlpError::BadConfig
        );
        validate_dbc_curve(
            &ctx.accounts.dbc_config,
            &ctx.accounts.dbc_pool,
            &ctx.accounts.token_config.mint,
            &ctx.accounts.token_config.key(),
        )?;
        let tc = &mut ctx.accounts.token_config;
        require!(tc.dbc_pool == Pubkey::default(), FlpError::BadConfig);
        tc.dbc_config = ctx.accounts.dbc_config.key();
        tc.dbc_pool = ctx.accounts.dbc_pool.key();
        Ok(())
    }

    /// Permissionless twin of `set_token_pool`, called after a launched token graduates.
    ///
    /// The DAMM v2 pool does not exist at registration time, so it cannot be passed then.
    /// Whoever notices the migration first — the creator, the keeper, a third party —
    /// can bind it, provided the pool really trades this token: it must be owned by the
    /// canonical AMM pinned in `config.cp_amm_program`, and its token-A mint must be this
    /// token's mint. Also requires the curve to be bound first, so `pool` never points at
    /// an AMM that the curve never fed.
    pub fn bind_token_pool(ctx: Context<BindTokenPool>) -> Result<()> {
        validate_damm_pool(
            &ctx.accounts.config,
            &ctx.accounts.token_config,
            &ctx.accounts.pool,
        )?;
        require!(ctx.accounts.token_config.pool == Pubkey::default(), FlpError::BadConfig);
        let tc = &mut ctx.accounts.token_config;
        tc.pool = ctx.accounts.pool.key();
        Ok(())
    }

    /// Pin the mother coin's DBC bonding curve. One shot, distributor only. Both accounts
    /// are checked to be owned by the real DBC program, so a look-alike program cannot be
    /// substituted. This is the account pair every `claim_curve_fee` call reads, never the
    /// caller's — a caller cannot point the claim at a curve he controls.
    pub fn set_fair_curve(
        ctx: Context<SetFairCurve>,
        dbc_config: Pubkey,
        dbc_pool: Pubkey,
    ) -> Result<()> {
        require_keys_eq!(
            ctx.accounts.authority.key(),
            ctx.accounts.config.distributor,
            FlpError::Unauthorized
        );
        let config_key = ctx.accounts.config.key();
        let c = &mut ctx.accounts.config;
        require!(
            c.dbc_config == Pubkey::default() && c.dbc_pool == Pubkey::default(),
            FlpError::BadConfig
        );
        require_keys_eq!(dbc_config, ctx.accounts.dbc_config.key(), FlpError::BadConfig);
        require_keys_eq!(dbc_pool, ctx.accounts.dbc_pool.key(), FlpError::BadConfig);
        validate_dbc_curve(
            &ctx.accounts.dbc_config,
            &ctx.accounts.dbc_pool,
            &c.fair_mint,
            &config_key,
        )?;
        c.dbc_config = dbc_config;
        c.dbc_pool = dbc_pool;
        Ok(())
    }

    /// Claim the mother coin's curve trading fee and park it in `sol_buffer`.
    /// Permissionless: any payer may pay the transaction fee, but the money can only land
    /// in the protocol's own buffer, because `sol_buffer` is a fixed-seed PDA of this
    /// program and the WSOL account being closed is owned by the config PDA. The DBC
    /// program itself charges 20% of the gross fee to Meteora; the remaining 80% is what
    /// arrives here (creator share set to 100% at config time).
    pub fn claim_curve_fee(ctx: Context<ClaimCurveFee>) -> Result<()> {
        let signer: &[&[u8]] = &[CONFIG_SEED, &[ctx.bumps.config]];

        // A previous claim closes the WSOL account; recreate it so this is repeatable.
        if ctx.accounts.wsol_ata.to_account_info().owner == &anchor_lang::system_program::ID {
            anchor_spl::associated_token::create_idempotent(CpiContext::new_with_signer(
                ctx.accounts.associated_token_program.to_account_info(),
                anchor_spl::associated_token::Create {
                    payer: ctx.accounts.payer.to_account_info(),
                    associated_token: ctx.accounts.wsol_ata.to_account_info(),
                    authority: ctx.accounts.config.to_account_info(),
                    mint: ctx.accounts.wsol_mint.to_account_info(),
                    system_program: ctx.accounts.system_program.to_account_info(),
                    token_program: ctx.accounts.wsol_token_program.to_account_info(),
                },
                &[signer],
            ))?;
        }

        let mut data = Vec::with_capacity(24);
        data.extend_from_slice(&DBC_CLAIM_CREATOR_TRADING_FEE_DISC);
        data.extend_from_slice(&0u64.to_le_bytes()); // max_amount_a: token side, fee is quote-only
        data.extend_from_slice(&u64::MAX.to_le_bytes()); // max_amount_b: all accrued SOL

        // `claim_creator_trading_fee`: the creator is 100% of the non-protocol share
        // (`creatorTradingFeePercentage = 100`), and the pool creator was transferred to
        // this config PDA, so the PDA signs. Meteora keeps its own 20% and never routes it here.
        let ix = Instruction {
            program_id: DBC_PROGRAM,
            accounts: vec![
                AccountMeta::new_readonly(DBC_POOL_AUTHORITY, false),
                AccountMeta::new(ctx.accounts.dbc_pool.key(), false),
                AccountMeta::new(ctx.accounts.fair_ata.key(), false),
                AccountMeta::new(ctx.accounts.wsol_ata.key(), false),
                AccountMeta::new(ctx.accounts.base_vault.key(), false),
                AccountMeta::new(ctx.accounts.quote_vault.key(), false),
                AccountMeta::new_readonly(ctx.accounts.fair_mint.key(), false),
                AccountMeta::new_readonly(ctx.accounts.wsol_mint.key(), false),
                AccountMeta::new_readonly(ctx.accounts.config.key(), true), // creator
                AccountMeta::new_readonly(ctx.accounts.fair_token_program.key(), false),
                AccountMeta::new_readonly(ctx.accounts.wsol_token_program.key(), false),
                AccountMeta::new_readonly(ctx.accounts.dbc_event_authority.key(), false),
                AccountMeta::new_readonly(DBC_PROGRAM, false),
            ],
            data,
        };

        invoke_signed(
            &ix,
            &[
                ctx.accounts.dbc_pool_authority.to_account_info(),
                ctx.accounts.dbc_pool.to_account_info(),
                ctx.accounts.fair_ata.to_account_info(),
                ctx.accounts.wsol_ata.to_account_info(),
                ctx.accounts.base_vault.to_account_info(),
                ctx.accounts.quote_vault.to_account_info(),
                ctx.accounts.fair_mint.to_account_info(),
                ctx.accounts.wsol_mint.to_account_info(),
                ctx.accounts.config.to_account_info(),
                ctx.accounts.fair_token_program.to_account_info(),
                ctx.accounts.wsol_token_program.to_account_info(),
                ctx.accounts.dbc_event_authority.to_account_info(),
                ctx.accounts.dbc_program.to_account_info(),
            ],
            &[signer],
        )?;

        // Unwrap: close the WSOL account straight into the protocol's SOL buffer.
        token_interface::close_account(CpiContext::new_with_signer(
            ctx.accounts.wsol_token_program.to_account_info(),
            token_interface::CloseAccount {
                account: ctx.accounts.wsol_ata.to_account_info(),
                destination: ctx.accounts.sol_buffer.to_account_info(),
                authority: ctx.accounts.config.to_account_info(),
            },
            &[signer],
        ))?;
        Ok(())
    }

    /// Split the SOL sitting in `sol_buffer` into the four legs, 40 / 30 / 20 / 10.
    /// The 40% burn leg goes to `buyback_buffer`, where `burn_fair_from_buyback` swaps it
    /// into FAIR and burns it — the burn stays a real market buy, not a paper entry.
    /// Permissionless: every destination is a fixed-seed PDA of this program.
    pub fn split_sol_fees(ctx: Context<SplitSolFees>) -> Result<()> {
        let rent = RENT_MIN_LAMPORTS;
        let mut distributable = ctx
            .accounts
            .sol_buffer
            .lamports()
            .checked_sub(rent)
            .ok_or(FlpError::InsufficientVault)?;
        require!(distributable > 0, FlpError::NothingToSplit);

        let signer: &[&[u8]] = &[SOL_BUFFER_SEED, &[ctx.bumps.sol_buffer]];

        // A destination that was never funded cannot receive a sub-rent amount, and a System
        // transfer that leaves it under the rent floor aborts the whole transaction. Top each
        // destination up to the floor first, out of the same distributable pot.
        let buyback = ctx.accounts.buyback_buffer.to_account_info();
        let dividend = ctx.accounts.dividend_vault.to_account_info();
        let liq = ctx.accounts.liq_vault.to_account_info();
        let ops = ctx.accounts.ops_vault.to_account_info();

        let mut i = 0usize;
        while i < 4 {
            let acct = match i {
                0 => buyback.clone(),
                1 => dividend.clone(),
                2 => liq.clone(),
                _ => ops.clone(),
            };
            let cur = acct.lamports();
            if cur < rent {
                let need = rent - cur;
                require!(need <= distributable, FlpError::InsufficientVault);
                let topup = system_instruction::transfer(&ctx.accounts.sol_buffer.key(), acct.key, need);
                invoke_signed(
                    &topup,
                    &[
                        ctx.accounts.sol_buffer.to_account_info(),
                        acct,
                        ctx.accounts.system_program.to_account_info(),
                    ],
                    &[signer],
                )?;
                distributable -= need;
            }
            i += 1;
        }
        require!(distributable > 0, FlpError::NothingToSplit);

        let burn_amt = ((distributable as u128) * (BPS_BURN as u128) / 10_000) as u64;
        let dividend_amt = ((distributable as u128) * (BPS_DIVIDEND as u128) / 10_000) as u64;
        let liq_amt = ((distributable as u128) * (BPS_LIQUIDITY as u128) / 10_000) as u64;
        let ops_amt = distributable
            .checked_sub(burn_amt + dividend_amt + liq_amt)
            .ok_or(FlpError::MathOverflow)?;

        let legs: [(anchor_lang::prelude::AccountInfo, u64); 4] = [
            (buyback, burn_amt),
            (dividend, dividend_amt),
            (liq, liq_amt),
            (ops, ops_amt),
        ];
        for (dest, amount) in legs {
            if amount == 0 {
                continue;
            }
            let pay = system_instruction::transfer(&ctx.accounts.sol_buffer.key(), dest.key, amount);
            invoke_signed(
                &pay,
                &[
                    ctx.accounts.sol_buffer.to_account_info(),
                    dest,
                    ctx.accounts.system_program.to_account_info(),
                ],
                &[signer],
            )?;
        }
        Ok(())
    }

    /// Same creator-fee claim as `claim_curve_fee`, but for a launched token's own bonding
    /// curve, signed by that token's `token_config` PDA (the pool creator must have been
    /// transferred to it at launch). Proceeds split 85 / 10 / 5: 85% straight to the token's
    /// creator wallet, 10% into the FAIR burn buffer, 5% into the FAIR liquidity vault —
    /// never into operations, which only ever receives the mother coin's 10% leg.
    /// Permissionless — any payer may push it; no wallet can redirect a lamport.
    pub fn claim_token_curve_fee(ctx: Context<ClaimTokenCurveFee>) -> Result<()> {
        require_keys_eq!(
            ctx.accounts.token_config.dbc_pool,
            ctx.accounts.dbc_pool.key(),
            FlpError::BadConfig
        );
        require_keys_eq!(
            ctx.accounts.token_config.mint,
            ctx.accounts.token_mint.key(),
            FlpError::BadConfig
        );
        require_keys_eq!(
            ctx.accounts.token_config.creator,
            ctx.accounts.creator_wallet.key(),
            FlpError::BadConfig
        );

        let bump = ctx.accounts.token_config.bump;
        let mint_key = ctx.accounts.token_mint.key();
        let seeds: &[&[u8]] = &[TOKEN_CFG_SEED, mint_key.as_ref(), &[bump]];
        let before = ctx.accounts.sol_buffer.lamports();

        let mut data = Vec::with_capacity(24);
        data.extend_from_slice(&DBC_CLAIM_CREATOR_TRADING_FEE_DISC);
        data.extend_from_slice(&0u64.to_le_bytes());
        data.extend_from_slice(&u64::MAX.to_le_bytes());

        let ix = Instruction {
            program_id: DBC_PROGRAM,
            accounts: vec![
                AccountMeta::new_readonly(DBC_POOL_AUTHORITY, false),
                AccountMeta::new(ctx.accounts.dbc_pool.key(), false),
                AccountMeta::new(ctx.accounts.token_ata.key(), false),
                AccountMeta::new(ctx.accounts.wsol_ata.key(), false),
                AccountMeta::new(ctx.accounts.token_base_vault.key(), false),
                AccountMeta::new(ctx.accounts.token_quote_vault.key(), false),
                AccountMeta::new_readonly(ctx.accounts.token_mint.key(), false),
                AccountMeta::new_readonly(ctx.accounts.wsol_mint.key(), false),
                AccountMeta::new_readonly(ctx.accounts.token_config.key(), true), // creator
                AccountMeta::new_readonly(ctx.accounts.token_base_program.key(), false),
                AccountMeta::new_readonly(ctx.accounts.wsol_token_program.key(), false),
                AccountMeta::new_readonly(ctx.accounts.dbc_event_authority.key(), false),
                AccountMeta::new_readonly(DBC_PROGRAM, false),
            ],
            data,
        };
        invoke_signed(
            &ix,
            &[
                ctx.accounts.dbc_pool_authority.to_account_info(),
                ctx.accounts.dbc_pool.to_account_info(),
                ctx.accounts.token_ata.to_account_info(),
                ctx.accounts.wsol_ata.to_account_info(),
                ctx.accounts.token_base_vault.to_account_info(),
                ctx.accounts.token_quote_vault.to_account_info(),
                ctx.accounts.token_mint.to_account_info(),
                ctx.accounts.wsol_mint.to_account_info(),
                ctx.accounts.token_config.to_account_info(),
                ctx.accounts.token_base_program.to_account_info(),
                ctx.accounts.wsol_token_program.to_account_info(),
                ctx.accounts.dbc_event_authority.to_account_info(),
                ctx.accounts.dbc_program.to_account_info(),
            ],
            &[seeds],
        )?;

        // Unwrap the fee WSOL straight into the protocol's SOL buffer.
        token_interface::close_account(CpiContext::new_with_signer(
            ctx.accounts.wsol_token_program.to_account_info(),
            token_interface::CloseAccount {
                account: ctx.accounts.wsol_ata.to_account_info(),
                destination: ctx.accounts.sol_buffer.to_account_info(),
                authority: ctx.accounts.token_config.to_account_info(),
            },
            &[seeds],
        ))?;

        // Gross includes the WSOL ATA rent that round-trips back; only the rest is fee income.
        let gross = ctx
            .accounts
            .sol_buffer
            .lamports()
            .checked_sub(before)
            .ok_or(FlpError::MathOverflow)?;
        let fee = gross.saturating_sub(WSOL_ATA_RENT);
        require!(fee > 0, FlpError::NothingToSplit);

        let to_creator = ((fee as u128) * (8_500u128) / 10_000u128) as u64;
        let to_burn = ((fee as u128) * (1_000u128) / 10_000u128) as u64;
        let to_liq = fee
            .checked_sub(to_creator + to_burn)
            .ok_or(FlpError::MathOverflow)?;

        let sol_signer: &[&[u8]] = &[SOL_BUFFER_SEED, &[ctx.bumps.sol_buffer]];
        // `tax_dest = 1` lets a public-good project waive its 85% into the FAIR liquidity
        // vault instead of its own wallet; the amount and every other leg stay identical.
        // A one-shot `fee_route` (decision 2) overrides both: 85% goes to the creator's own
        // program-owned account. The platform no longer controls those funds afterwards.
        let creator_dest = if let Some(fr) = &ctx.accounts.fee_route {
            let fd = ctx.accounts.fee_dest.as_ref().ok_or(FlpError::BadConfig)?;
            require_keys_eq!(fd.key(), fr.dest, FlpError::BadConfig);
            fd.to_account_info()
        } else if ctx.accounts.token_config.tax_dest == 1 {
            ctx.accounts.liq_vault.to_account_info()
        } else {
            ctx.accounts.creator_wallet.to_account_info()
        };
        let dests: [(anchor_lang::prelude::AccountInfo, u64); 3] = [
            (creator_dest, to_creator),
            (ctx.accounts.buyback_buffer.to_account_info(), to_burn),
            (ctx.accounts.liq_vault.to_account_info(), to_liq),
        ];
        for (dest, amount) in dests {
            if amount == 0 {
                continue;
            }
            // A never-funded PDA cannot hold a sub-rent balance; top it to the floor first.
            let cur = dest.lamports();
            let total = if cur < RENT_MIN_LAMPORTS {
                amount
                    .checked_add(RENT_MIN_LAMPORTS - cur)
                    .ok_or(FlpError::MathOverflow)?
            } else {
                amount
            };
            let pay = system_instruction::transfer(&ctx.accounts.sol_buffer.key(), dest.key, total);
            invoke_signed(
                &pay,
                &[
                    ctx.accounts.sol_buffer.to_account_info(),
                    dest,
                    ctx.accounts.system_program.to_account_info(),
                ],
                &[sol_signer],
            )?;
        }
        Ok(())
    }

    /// Turn parked buyback SOL into FAIR and burn it: SOL → FAIR on the FAIR pool, then burn.
    pub fn burn_fair_from_buyback(
        ctx: Context<BurnFairFromBuyback>,
        amount_lamports: u64,
        min_fair_out: u64,
    ) -> Result<()> {
        require!(
            amount_lamports >= RENT_MIN_LAMPORTS,
            FlpError::InsufficientVault
        );
        require!(
            ctx.accounts.buyback_buffer.lamports() >= amount_lamports,
            FlpError::InsufficientVault
        );
        // B-1a: only the distributor (keeper) may spend the buyback buffer. A permissionless
        // burn let anyone sandwich the protocol's own buyback with min_fair_out = 0.
        require_keys_eq!(
            ctx.accounts.payer.key(),
            ctx.accounts.config.distributor,
            FlpError::Unauthorized
        );
        // B-1b: on-chain slippage floor. Never trust a caller-supplied zero: derive the
        // constant-product expectation from the pool vaults and require min_fair_out to sit
        // within 500 bps of it. The keeper quotes the fee-adjusted SDK output with 300 bps
        // slippage (~96.5% of this pre-fee estimate), so honest calls always clear the floor
        // while a zero/minimal min_fair_out sandwich is rejected on-chain.
        require!(min_fair_out > 0, FlpError::SlippageExceeded);
        // Scope the data borrows so they are released before the swap CPI mutates the vaults.
        let (vault_fair, vault_sol) = {
            let fair_vault_data = ctx.accounts.token_a_vault.try_borrow_data()?;
            let wsol_vault_data = ctx.accounts.token_b_vault.try_borrow_data()?;
            require!(
                fair_vault_data.len() >= 72 && wsol_vault_data.len() >= 72,
                FlpError::BadConfig
            );
            // SPL and Token-2022 share the base layout: amount is the u64 at offset 64.
            (
                u64::from_le_bytes(
                    fair_vault_data[64..72].try_into().map_err(|_| FlpError::BadConfig)?,
                ),
                u64::from_le_bytes(
                    wsol_vault_data[64..72].try_into().map_err(|_| FlpError::BadConfig)?,
                ),
            )
        };
        let expected_out = (vault_fair as u128)
            .checked_mul(amount_lamports as u128)
            .ok_or(FlpError::MathOverflow)?
            .checked_div(
                (vault_sol as u128)
                    .checked_add(amount_lamports as u128)
                    .ok_or(FlpError::MathOverflow)?,
            )
            .ok_or(FlpError::MathOverflow)?;
        let floor = expected_out
            .checked_mul(9500)
            .ok_or(FlpError::MathOverflow)?
            .checked_div(10000)
            .ok_or(FlpError::MathOverflow)?;
        require!((min_fair_out as u128) >= floor, FlpError::SlippageExceeded);

        let signer: &[&[u8]] = &[CONFIG_SEED, &[ctx.bumps.config]];

        if ctx.accounts.wsol_ata.to_account_info().owner == &anchor_lang::system_program::ID {
            anchor_spl::associated_token::create_idempotent(CpiContext::new_with_signer(
                ctx.accounts.associated_token_program.to_account_info(),
                anchor_spl::associated_token::Create {
                    payer: ctx.accounts.payer.to_account_info(),
                    associated_token: ctx.accounts.wsol_ata.to_account_info(),
                    authority: ctx.accounts.config.to_account_info(),
                    mint: ctx.accounts.wsol_mint.to_account_info(),
                    system_program: ctx.accounts.system_program.to_account_info(),
                    token_program: ctx.accounts.wsol_token_program.to_account_info(),
                },
                &[signer],
            ))?;
        }

        // move SOL out of the system-owned buffer into the WSOL account, then sync
        let move_ix = system_instruction::transfer(
            &ctx.accounts.buyback_buffer.key(),
            &ctx.accounts.wsol_ata.key(),
            amount_lamports,
        );
        invoke_signed(
            &move_ix,
            &[
                ctx.accounts.buyback_buffer.to_account_info(),
                ctx.accounts.wsol_ata.to_account_info(),
                ctx.accounts.system_program.to_account_info(),
            ],
            &[&[BUYBACK_BUFFER_SEED, &[ctx.bumps.buyback_buffer]]],
        )?;
        token_interface::sync_native(CpiContext::new(
            ctx.accounts.wsol_token_program.to_account_info(),
            token_interface::SyncNative {
                account: ctx.accounts.wsol_ata.to_account_info(),
            },
        ))?;

        // Only burn what this call actually bought: the ATA may still hold an earlier
        // residue, and burning that too would silently destroy value.
        let fair_before = ctx.accounts.fair_ata.amount;
        let swap_ix = meteora_damm_rust_sdk::instructions::Swap {
            pool_authority: ctx.accounts.damm_pool_authority.key(),
            pool: ctx.accounts.pool.key(),
            input_token_account: ctx.accounts.wsol_ata.to_account_info().key(),
            output_token_account: ctx.accounts.fair_ata.to_account_info().key(),
            token_a_vault: ctx.accounts.token_a_vault.key(),
            token_b_vault: ctx.accounts.token_b_vault.key(),
            token_a_mint: ctx.accounts.fair_mint.key(),
            token_b_mint: ctx.accounts.wsol_mint.key(),
            payer: ctx.accounts.config.to_account_info().key(),
            token_a_program: ctx.accounts.fair_token_program.key(),
            token_b_program: ctx.accounts.wsol_token_program.key(),
            referral_token_account: None,
            event_authority: ctx.accounts.damm_event_authority.key(),
            program: ctx.accounts.damm_program.key(),
        }
        .instruction(meteora_damm_rust_sdk::instructions::SwapInstructionArgs {
            amount_in: amount_lamports,
            minimum_amount_out: min_fair_out,
        });
        anchor_lang::solana_program::program::invoke_signed(
            &conv_ix!(swap_ix, ctx.accounts.damm_program.key()),
            &[
                ctx.accounts.config.to_account_info(),
                ctx.accounts.damm_pool_authority.to_account_info(),
                ctx.accounts.pool.to_account_info(),
                ctx.accounts.wsol_ata.to_account_info(),
                ctx.accounts.fair_ata.to_account_info(),
                ctx.accounts.token_a_vault.to_account_info(),
                ctx.accounts.token_b_vault.to_account_info(),
                ctx.accounts.fair_mint.to_account_info(),
                ctx.accounts.wsol_mint.to_account_info(),
                ctx.accounts.fair_token_program.to_account_info(),
                ctx.accounts.wsol_token_program.to_account_info(),
                ctx.accounts.damm_event_authority.to_account_info(),
                ctx.accounts.damm_program.to_account_info(),
            ],
            &[signer],
        )?;

        // burn whatever FAIR the swap produced
        ctx.accounts.fair_ata.reload()?;
        let bought = ctx
            .accounts
            .fair_ata
            .amount
            .checked_sub(fair_before)
            .ok_or(FlpError::MathOverflow)?;
        require!(bought > 0, FlpError::NothingToSplit);
        token_interface::burn(
            CpiContext::new_with_signer(
                ctx.accounts.fair_token_program.to_account_info(),
                Burn {
                    mint: ctx.accounts.fair_mint.to_account_info(),
                    from: ctx.accounts.fair_ata.to_account_info(),
                    authority: ctx.accounts.config.to_account_info(),
                },
                &[signer],
            ),
            bought,
        )?;
        let cfg = &mut ctx.accounts.config;
        cfg.total_burned = cfg
            .total_burned
            .checked_add(bought)
            .ok_or(FlpError::MathOverflow)?;

        // close the WSOL account so no stray lamports are stranded
        token_interface::close_account(CpiContext::new_with_signer(
            ctx.accounts.wsol_token_program.to_account_info(),
            token_interface::CloseAccount {
                account: ctx.accounts.wsol_ata.to_account_info(),
                destination: ctx.accounts.buyback_buffer.to_account_info(),
                authority: ctx.accounts.config.to_account_info(),
            },
            &[signer],
        ))?;
        Ok(())
    }

    /// Release one monthly tenth of the FAIR developer allocation to the beneficiary.
    /// Permissionless: anyone may push the release, but the tokens can only ever land in
    /// `config.dev_beneficiary` (bound by the ATA constraint). 180-day cliff from
    /// `dev_vest_start`, then ten 30-day periods — fully unlocked on day 480. Note the
    /// cliff only starts the clock: the first 10% needs a full period (day 210), so a
    /// claim on day 181 still returns `NothingToSplit`.
    ///
    /// NOTE: the release is a plain Token-2022 transfer and carries no tax: the 0.5% is
    /// charged only on a pool trade, in SOL, so every release arrives in full and the
    /// beneficiary ends up with exactly 5% of supply.
    pub fn claim_dev_vested(ctx: Context<ClaimDevVested>) -> Result<()> {
        let cfg = &ctx.accounts.config;
        let now = Clock::get()?.unix_timestamp;
        let elapsed = now
            .checked_sub(cfg.dev_vest_start)
            .ok_or(FlpError::MathOverflow)?;
        let periods: u64 = if elapsed < DEV_CLIFF_SECONDS {
            0
        } else {
            (((elapsed - DEV_CLIFF_SECONDS) / DEV_PERIOD_SECONDS) as u64).min(DEV_RELEASES)
        };
        // u128 intermediate: 5e7 * 10 still fits, but the ratio must stay exact.
        let vested =
            ((cfg.dev_vest_total as u128) * (periods as u128) / (DEV_RELEASES as u128)) as u64;
        let claimable = vested
            .checked_sub(cfg.dev_vest_claimed)
            .ok_or(FlpError::MathOverflow)?;
        require!(claimable > 0, FlpError::NothingToSplit);

        let signer: &[&[u8]] = &[DEV_VAULT_SEED, &[ctx.bumps.dev_vault]];
        token_interface::transfer_checked(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                token_interface::TransferChecked {
                    from: ctx.accounts.dev_ata.to_account_info(),
                    mint: ctx.accounts.fair_mint.to_account_info(),
                    to: ctx.accounts.beneficiary_ata.to_account_info(),
                    authority: ctx.accounts.dev_vault.to_account_info(),
                },
                &[signer],
            ),
            claimable,
            ctx.accounts.fair_mint.decimals,
        )?;

        let cfg = &mut ctx.accounts.config;
        cfg.dev_vest_claimed = cfg
            .dev_vest_claimed
            .checked_add(claimable)
            .ok_or(FlpError::MathOverflow)?;
        Ok(())
    }

    /// Move the operations leg out of `ops_vault` to its single configured destination.
    ///
    /// The vault is program-owned, so a system transfer cannot use it as the source
    /// ("Transfer: `from` must not carry data" and a program-owned payer is rejected);
    /// this rebalances lamports directly instead. The rent-exempt floor is kept so the
    /// PDA survives between settlements, and the destination is pinned to
    /// `config.ops_dest`, so nobody — including the caller — can redirect the money.
    pub fn withdraw_ops(ctx: Context<WithdrawOps>) -> Result<()> {
        require_keys_eq!(
            ctx.accounts.ops_dest.key(),
            ctx.accounts.config.ops_dest,
            FlpError::Unauthorized
        );
        let balance = ctx.accounts.ops_vault.lamports();
        let amount = balance
            .checked_sub(RENT_MIN_LAMPORTS)
            .ok_or(FlpError::NothingToSplit)?;
        require!(amount > 0, FlpError::NothingToSplit);

        let from = ctx.accounts.ops_vault.to_account_info();
        let to = ctx.accounts.ops_dest.to_account_info();
        **from.try_borrow_mut_lamports()? = from
            .lamports()
            .checked_sub(amount)
            .ok_or(FlpError::MathOverflow)?;
        **to.try_borrow_mut_lamports()? = to
            .lamports()
            .checked_add(amount)
            .ok_or(FlpError::MathOverflow)?;
        Ok(())
    }

    /// Distributor-only: adjust the liquidity top-up threshold in lamports (decision 3).
    /// Devnet lowers it so the add-liquidity path can actually fire on test water.
    pub fn set_liq_topup_threshold(ctx: Context<SetThreshold>, threshold: u64) -> Result<()> {
        require_keys_eq!(
            ctx.accounts.distributor.key(),
            ctx.accounts.config.distributor,
            FlpError::Unauthorized
        );
        require!(threshold > 0, FlpError::BadConfig);
        ctx.accounts.config.liq_topup_threshold = threshold;
        Ok(())
    }

    /// Distributor-only: adjust the dividend round threshold in lamports (decision 4).
    pub fn set_dividend_threshold(ctx: Context<SetThreshold>, threshold: u64) -> Result<()> {
        require_keys_eq!(
            ctx.accounts.distributor.key(),
            ctx.accounts.config.distributor,
            FlpError::Unauthorized
        );
        require!(threshold > 0, FlpError::BadConfig);
        ctx.accounts.config.dividend_threshold = threshold;
        Ok(())
    }

    /// Creator-only, one-shot: route this token's 85% creator leg to a program-owned account
    /// (decision 2). The `init` makes it irreversible — a second call fails because the
    /// FeeRoute PDA already exists. `dest` must be owned by a program (not a plain system
    /// wallet) and rent-funded, so the funds land in an account the creator's program controls.
    /// Once set, the platform no longer holds or redirects those funds.
    pub fn set_token_fee_route(ctx: Context<SetTokenFeeRoute>, dest: Pubkey) -> Result<()> {
        require_keys_eq!(
            ctx.accounts.creator.key(),
            ctx.accounts.token_config.creator,
            FlpError::Unauthorized
        );
        require!(dest != Pubkey::default(), FlpError::BadConfig);
        require!(
            ctx.accounts.dest.owner != &anchor_lang::system_program::ID,
            FlpError::BadConfig
        );
        require!(ctx.accounts.dest.lamports() >= RENT_MIN_LAMPORTS, FlpError::BadConfig);
        require!(!ctx.accounts.dest.executable, FlpError::BadConfig);
        require!(!ctx.accounts.dest.data_is_empty(), FlpError::BadConfig);
        let fr = &mut ctx.accounts.fee_route;
        fr.mint = ctx.accounts.token_config.mint;
        fr.dest = dest;
        fr.bump = ctx.bumps.fee_route;
        Ok(())
    }

    /// Treasury rotation (decision 10/12): the CURRENT holder of a receiving wallet may hand
    /// it over to a new address (cold wallet -> multisig). kind 0 = ops_dest, kind 1 =
    /// distributor. Only the current holder signs, so custody can never be seized by a third
    /// party. Amounts, the 4/3/2/1 and 85/10/5 ratios, the 5% dev allocation
    /// (`dev_beneficiary` stays immutable per decision 3) and the vesting curve are never
    /// touched — only the receiving wallet address rotates. Repeatable, no timelock (6A).
    pub fn set_treasury(ctx: Context<SetTreasury>, kind: u8, new_dest: Pubkey) -> Result<()> {
        require!(new_dest != Pubkey::default(), FlpError::BadConfig);
        let holder = ctx.accounts.current_holder.key();
        let cfg = &mut ctx.accounts.config;
        match kind {
            0 => {
                require_keys_eq!(holder, cfg.ops_dest, FlpError::Unauthorized);
                cfg.ops_dest = new_dest;
            }
            1 => {
                require_keys_eq!(holder, cfg.distributor, FlpError::Unauthorized);
                cfg.distributor = new_dest;
            }
            _ => return Err(FlpError::BadConfig.into()),
        }
        Ok(())
    }

    /// Rotate the dividend-signing authority (cold wallet → multisig). Only the CURRENT
    /// authority signs, so custody can never be seized by a third party. Repeatable.
    pub fn set_dividend_auth(ctx: Context<SetDividendAuth>, new_authority: Pubkey) -> Result<()> {
        require!(new_authority != Pubkey::default(), FlpError::BadConfig);
        let da = &mut ctx.accounts.dividend_auth;
        require_keys_eq!(ctx.accounts.current_authority.key(), da.authority, FlpError::Unauthorized);
        da.authority = new_authority;
        Ok(())
    }
}



// ---------------------------------------------------------------- state
pub const CONFIG_SEED: &[u8] = b"config";
pub const DIVIDEND_VAULT_SEED: &[u8] = b"dividend_vault";
pub const OPS_VAULT_SEED: &[u8] = b"ops_vault";
pub const LIQ_VAULT_SEED: &[u8] = b"liq_vault";
/// Independent PDA holding the dividend-round signing authority. Kept separate from
/// `distributor` (the keeper's hot key that fires auto top-ups) so the dividend signer can
/// be a cold wallet / multisig without disabling automated liquidity. Seeds ["dividend_auth"].
pub const DIVIDEND_AUTH_SEED: &[u8] = b"dividend_auth";
/// System-owned SOL buffer, used to wrap SOL out of the program's own vaults.
pub const SOL_BUFFER_SEED: &[u8] = b"sol_buffer";
/// Rate-limit state for automated liquidity top-ups. Seeds ["liq_guard"].
pub const LIQ_GUARD_SEED: &[u8] = b"liq_guard";
/// Platform-wide launch counter, read by the site for "tokens launched".
pub const STATS_SEED: &[u8] = b"stats";
pub const LAUNCH_RECEIPT_SEED: &[u8] = b"launch_receipt";
/// 20 SOL floor for a dividend round — set deliberately low so the feature actually fires.
pub const DIVIDEND_THRESHOLD_LAMPORTS: u64 = 20 * 1_000_000_000;
/// Hard ceiling on a single dividend round: 200 SOL.
pub const DIVIDEND_MAX_LAMPORTS: u64 = 200 * 1_000_000_000;
/// Minimum sol_buffer balance retained below the amount used by auto_add_liquidity.
/// There is deliberately no aggregate FAIR add-cap and no post-cap sweep instruction.
pub const LIQ_TOPUP_THRESHOLD_LAMPORTS: u64 = 20 * 1_000_000_000;
/// Rent-exempt minimum for a zero-data account; keeps the vaults alive at 0 balance.
pub const RENT_MIN_LAMPORTS: u64 = 890_880;
/// Rent of a Token-2022 associated token account (165 bytes + extensions). Every claim
/// creates and then closes one WSOL ATA, so this much of the received lamports is a
/// round-trip refund, never fee income.
pub const WSOL_ATA_RENT: u64 = 2_039_280;
/// Holds the FAIR mother-coin developer allocation until each monthly release.
/// Global (not per-mint): there is exactly one FAIR, seeded ["dev_vault"].
pub const DEV_VAULT_SEED: &[u8] = b"dev_vault";

/// Per-launch token config PDA: seeds ["token_cfg", mint].
pub const TOKEN_CFG_SEED: &[u8] = b"token_cfg";
/// System-owned SOL buffer that parks the buyback proceeds until they are burned into FAIR.
pub const BUYBACK_BUFFER_SEED: &[u8] = b"buyback_buffer";
/// Per-token one-shot fee route PDA: seeds ["fee_route", mint]. Holds the creator-chosen
/// program-owned destination of the 85% leg (decision 2).
pub const FEE_ROUTE_SEED: &[u8] = b"fee_route";
/// The only DBC / DAMM program this treasury will ever call. Hard-coded so a hostile
/// `initialize_config` cannot point the treasury at a fake AMM.
pub const CP_AMM_PROGRAM_ID: Pubkey =
    pubkey!("cpamdpZCGKUy5JxQXB4dcpGPiikHawvSWAd6mEn1sGG");

/// Byte offsets inside a DBC `Pool` account (counted from byte 0, discriminator included).
/// Measured on a live local-validator pool rather than copied from a version-pinned IDL,
/// so a DBC upgrade that reorders the struct shows up as a `bind_token_curve` failure
/// instead of a silently wrong binding.
const DBC_POOL_CONFIG_OFFSET: usize = 72;
const DBC_POOL_CREATOR_OFFSET: usize = 104;
const DBC_POOL_BASE_MINT_OFFSET: usize = 136;
const DBC_POOL_QUOTE_RESERVE_OFFSET: usize = 240;
/// Byte offset of `token_a_mint` inside a DAMM v2 `Pool` account. Mirrors the SDK's
/// `POOL_TOKEN_A_MINT_OFFSET`; checked against the live pools the same way.
const DAMM_POOL_TOKEN_A_MINT_OFFSET: usize = 168;
const DAMM_POOL_COLLECT_FEE_MODE_OFFSET: usize = 484;
/// `creator` pubkey of a CP-AMM pool. A pool produced by the DBC graduation migration is
/// created by the DBC pool authority; a pool squat-initialized by anyone else carries that
/// person's key here, so this field is the on-chain proof of "real migration pool".
const DAMM_POOL_CREATOR_OFFSET: usize = 648;

/// Read a `Pubkey` out of raw account data at a fixed offset, failing closed when the
/// account is shorter than the field (an upgraded or impostor account must never bind).
fn pubkey_at(data: &[u8], offset: usize) -> Result<Pubkey> {
    let bytes = data.get(offset..offset + 32).ok_or(FlpError::BadConfig)?;
    let arr: [u8; 32] = bytes.try_into().map_err(|_| FlpError::BadConfig)?;
    Ok(Pubkey::new_from_array(arr))
}

#[account]
#[derive(InitSpace)]
pub struct LiqGuard {
    /// Slot of the last accepted `auto_add_liquidity`; 0 = never fired.
    pub last_slot: u64,
    pub bump: u8,
}

#[account]
#[derive(InitSpace)]
pub struct TokenConfig {
    pub mint: Pubkey,
    pub creator: Pubkey,
    /// 0 = 85% to the creator, 1 = 85% waived into the FAIR liquidity vault.
    pub tax_dest: u8,
    /// The DAMM v2 pool this token was migrated into. `Pubkey::default` until
    /// `set_token_pool` writes it (distributor only, one shot). Every keeper that sells a
    /// bucket of this token reads the pool from here, never from the caller, so a caller
    /// cannot route the bucket into a pool he created himself.
    pub pool: Pubkey,
    /// The DBC config this token's bonding curve was created from. Set once via
    /// `set_token_curve` (distributor only), immutable afterwards.
    pub dbc_config: Pubkey,
    /// The token's own DBC bonding curve. Its pool creator must have been transferred to
    /// this `token_config` PDA, so the PDA — not a wallet — is the only fee signer.
    pub dbc_pool: Pubkey,
    pub bump: u8,
}

#[account]
#[derive(InitSpace)]
pub struct Config {
    pub fair_mint: Pubkey,
    pub distributor: Pubkey,
    pub cp_amm_program: Pubkey,
    pub fair_pool: Pubkey,
    pub dividend_vault_bump: u8,
    pub ops_vault_bump: u8,
    pub liq_vault_bump: u8,
    pub dividend_round: u64,
    pub total_dividends: u64,
    pub total_burned: u64,
    /// Lamports already promised by posted rounds but not yet claimed. A new round can
    /// only promise what is left after this, so unclaimed shares are never double-counted.
    pub dividend_outstanding: u64,
    /// FAIR mother-coin developer allocation: a fixed 50,000,000 tokens, released to
    /// `dev_beneficiary` in ten monthly tenths after a 180-day cliff counted from
    /// `dev_vest_start`. Sub-coins launched on the platform have no such allocation.
    pub dev_beneficiary: Pubkey,
    pub dev_vest_start: i64,
    pub dev_vest_total: u64,
    pub dev_vest_claimed: u64,
    /// Single immutable destination of the 10% operations leg, once it is sold for SOL.
    pub ops_dest: Pubkey,
    /// The DBC config account the mother coin's bonding curve was created from. Set once
    /// by `set_fair_curve` (distributor only). Immutable afterwards, so the curve whose fees
    /// the protocol may claim can never be swapped for a different one.
    pub dbc_config: Pubkey,
    /// The DBC pool (bonding curve) of the mother coin. Same one-shot lock as `dbc_config`.
    pub dbc_pool: Pubkey,
    /// The only DBC template accepted for subsequently launched sub-tokens.
    pub launch_dbc_config: Pubkey,
    /// Minimum `sol_buffer` balance (lamports) before `auto_add_liquidity` may fire.
    /// Parameterised (decision 3): Devnet runs a small threshold, mainnet sets 20 SOL.
    /// Adjustable by the distributor via `set_liq_topup_threshold`.
    pub liq_topup_threshold: u64,
    /// Minimum `dividend_vault` balance (lamports) before a dividend round may be posted.
    /// Parameterised (decision 4): adjustable via `set_dividend_threshold`.
    pub dividend_threshold: u64,
}

/// One-shot, creator-set destination of a token's 85% fee leg (decision 2). Created by
/// `set_token_fee_route`; the `init` makes it permanent. `dest` is a program-owned account.
#[account]
#[derive(InitSpace)]
pub struct FeeRoute {
    pub mint: Pubkey,
    pub dest: Pubkey,
    pub bump: u8,
}

/// Signing authority for dividend rounds, kept in its own PDA so it can be a cold wallet /
/// multisig independent of `distributor` (the keeper's hot key). `init` is distributor-only;
/// `set` is signed by the current authority, so custody rotates by consent, never by seizure.
#[account]
#[derive(InitSpace)]
pub struct DividendAuth {
    pub authority: Pubkey,
    pub bump: u8,
}

/// Cliff before any dev token unlocks: 180 days.
pub const DEV_CLIFF_SECONDS: i64 = 180 * 86_400;
/// One release period: 30 days. Ten periods after the 180-day cliff, so the allocation
/// is fully unlocked on day 480 (180 + 10×30), not day 450.
pub const DEV_PERIOD_SECONDS: i64 = 30 * 86_400;
/// Number of equal monthly releases.
pub const DEV_RELEASES: u64 = 10;

/// `initialize_config` is gated by the program's live upgrade authority (read from
/// ProgramData), not a hard-coded address: the same bytecode inits on Devnet and Mainnet.
/// Mainnet order: deploy under the Ledger upgrade authority → init → then rotate/renounce.

#[account]
#[derive(InitSpace)]
pub struct PlatformStats {
    pub total_launched: u64,
    pub total_raised_lamports: u64,
}

#[account]
#[derive(InitSpace)]
pub struct LaunchReceipt {
    pub mint: Pubkey,
    pub bump: u8,
}

#[account]
#[derive(InitSpace)]
pub struct DividendRound {
    pub round: u64,
    pub root: [u8; 32],
    pub amount: u64,
    pub claimed: u64,
    pub created_at: i64,
}

#[account]
#[derive(InitSpace)]
pub struct ClaimRecord {
    pub round: u64,
    pub claimant: Pubkey,
    pub claimed: u64,
}

// ---------------------------------------------------------------- contexts

#[derive(Accounts)]
#[instruction(fair_mint: Pubkey)]
pub struct InitializeConfig<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(init, payer = payer, space = 8 + Config::INIT_SPACE, seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    #[account(init, payer = payer, space = 8 + PlatformStats::INIT_SPACE, seeds = [STATS_SEED], bump)]
    pub stats: Account<'info, PlatformStats>,
    #[account(init, payer = payer, space = 8 + DividendAuth::INIT_SPACE, seeds = [DIVIDEND_AUTH_SEED], bump)]
    pub dividend_auth: Account<'info, DividendAuth>,
    /// CHECK: lamport-only vault, created here.
    #[account(mut, seeds = [DIVIDEND_VAULT_SEED], bump)]
    pub dividend_vault: UncheckedAccount<'info>,
    /// CHECK: lamport-only vault.
    #[account(mut, seeds = [OPS_VAULT_SEED], bump)]
    pub ops_vault: UncheckedAccount<'info>,
    /// CHECK: lamport-only vault.
    #[account(mut, seeds = [LIQ_VAULT_SEED], bump)]
    pub liq_vault: UncheckedAccount<'info>,
    /// CHECK: lamport-only vault holding the FAIR developer allocation.
    #[account(mut, seeds = [DEV_VAULT_SEED], bump)]
    pub dev_vault: UncheckedAccount<'info>,
    /// CHECK: system-owned buffer PDA, the spendable liquidity vault.
    #[account(mut, seeds = [SOL_BUFFER_SEED], bump)]
    pub sol_buffer: UncheckedAccount<'info>,
    /// CHECK: this program's ProgramData account; upgrade authority read in the handler.
    pub program_data: UncheckedAccount<'info>,
    /// The live FAIR mint, used only to fool-proof `dev_vest_total == supply / 20`.
    #[account(address = fair_mint)]
    pub fair_mint_acc: InterfaceAccount<'info, Mint>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct RecordLaunch<'info> {
    #[account(seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    #[account(mut, seeds = [STATS_SEED], bump)]
    pub stats: Account<'info, PlatformStats>,
    pub mint: InterfaceAccount<'info, Mint>,
    #[account(
        seeds = [TOKEN_CFG_SEED, mint.key().as_ref()], bump = token_config.bump,
        constraint = token_config.mint == mint.key() && token_config.dbc_pool != Pubkey::default() @ FlpError::BadConfig
    )]
    pub token_config: Account<'info, TokenConfig>,
    /// CHECK: pinned curve, owner and address verified here; quote_reserve is read in the handler.
    #[account(owner = DBC_PROGRAM, address = token_config.dbc_pool)]
    pub dbc_pool: UncheckedAccount<'info>,
    #[account(
        init, payer = authority, space = 8 + LaunchReceipt::INIT_SPACE,
        seeds = [LAUNCH_RECEIPT_SEED, mint.key().as_ref()], bump
    )]
    pub launch_receipt: Account<'info, LaunchReceipt>,
    #[account(mut, address = config.distributor @ FlpError::Unauthorized)]
    pub authority: Signer<'info>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct InitStats<'info> {
    pub payer: Signer<'info>,
    #[account(seeds = [STATS_SEED], bump)]
    pub stats: Account<'info, PlatformStats>,
}

#[derive(Accounts)]
pub struct InitTokenConfig<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    pub mint: InterfaceAccount<'info, Mint>,
    /// The 85% leg goes to this wallet, so this account must actually sign: a front-runner
    /// can no longer register somebody else's wallet as the creator.
    pub creator: Signer<'info>,
    #[account(
        init, payer = payer, space = 8 + TokenConfig::INIT_SPACE,
        seeds = [TOKEN_CFG_SEED, mint.key().as_ref()], bump
    )]
    pub token_config: Account<'info, TokenConfig>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct SetTokenPool<'info> {
    #[account(seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    pub mint: InterfaceAccount<'info, Mint>,
    #[account(
        mut,
        seeds = [TOKEN_CFG_SEED, mint.key().as_ref()],
        bump = token_config.bump,
        constraint = token_config.mint == mint.key() @ FlpError::BadConfig
    )]
    pub token_config: Account<'info, TokenConfig>,
    /// CHECK: DAMM v2 pool; its owner must be the canonical AMM, checked in the handler.
    pub pool: UncheckedAccount<'info>,
    /// CHECK: must equal config.cp_amm_program.
    #[account(address = config.cp_amm_program)]
    pub damm_program: UncheckedAccount<'info>,
    #[account(mut)]
    pub authority: Signer<'info>,
}

/// No signer at all: the four facts checked in the handler are the whole authorisation.
#[derive(Accounts)]
pub struct BindTokenCurve<'info> {
    #[account(seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    pub mint: InterfaceAccount<'info, Mint>,
    #[account(
        mut,
        seeds = [TOKEN_CFG_SEED, mint.key().as_ref()],
        bump = token_config.bump,
        constraint = token_config.mint == mint.key() @ FlpError::BadConfig
    )]
    pub token_config: Account<'info, TokenConfig>,
    /// CHECK: must be owned by the DBC program; checked in the handler.
    pub dbc_config: UncheckedAccount<'info>,
    /// CHECK: must be owned by the DBC program; its config / creator / base mint fields
    /// are read at fixed offsets in the handler.
    pub dbc_pool: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct BindTokenPool<'info> {
    #[account(seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    pub mint: InterfaceAccount<'info, Mint>,
    #[account(
        mut,
        seeds = [TOKEN_CFG_SEED, mint.key().as_ref()],
        bump = token_config.bump,
        constraint = token_config.mint == mint.key() @ FlpError::BadConfig
    )]
    pub token_config: Account<'info, TokenConfig>,
    /// CHECK: DAMM v2 pool; its owner and token-A mint are checked in the handler.
    pub pool: UncheckedAccount<'info>,
    /// CHECK: must equal config.cp_amm_program.
    #[account(address = config.cp_amm_program)]
    pub damm_program: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct SetTokenCurve<'info> {
    #[account(seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    pub mint: InterfaceAccount<'info, Mint>,
    #[account(
        mut,
        seeds = [TOKEN_CFG_SEED, mint.key().as_ref()],
        bump = token_config.bump,
        constraint = token_config.mint == mint.key() @ FlpError::BadConfig
    )]
    pub token_config: Account<'info, TokenConfig>,
    /// CHECK: DBC config account; owner must be the DBC program, checked in the handler.
    pub dbc_config: UncheckedAccount<'info>,
    /// CHECK: the token's bonding curve; owner must be the DBC program, checked in the handler.
    pub dbc_pool: UncheckedAccount<'info>,
    #[account(mut)]
    pub authority: Signer<'info>,
}

#[derive(Accounts)]
pub struct SetFairCurve<'info> {
    #[account(mut, seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    #[account(mut)]
    pub authority: Signer<'info>,
    /// CHECK: DBC config account; owner must be the DBC program, enforced in the handler.
    pub dbc_config: UncheckedAccount<'info>,
    /// CHECK: DBC bonding curve; owner must be the DBC program, enforced in the handler.
    pub dbc_pool: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct ClaimCurveFee<'info> {
    #[account(seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    /// CHECK: pinned curve config; must match `config.dbc_config`.
    #[account(constraint = dbc_config.key() == config.dbc_config @ FlpError::BadConfig)]
    pub dbc_config: UncheckedAccount<'info>,
    /// CHECK: pinned curve; must match `config.dbc_pool`.
    #[account(mut, constraint = dbc_pool.key() == config.dbc_pool @ FlpError::BadConfig)]
    pub dbc_pool: UncheckedAccount<'info>,
    /// Mutable: burning is not done here, but the DBC claim path may touch the mint meta.
    #[account(mut, constraint = fair_mint.key() == config.fair_mint @ FlpError::BadConfig)]
    pub fair_mint: InterfaceAccount<'info, Mint>,
    pub wsol_mint: InterfaceAccount<'info, Mint>,
    /// Fee receiver on the token side (quote-only mode leaves it untouched).
    #[account(mut, token::mint = fair_mint, token::authority = config)]
    pub fair_ata: InterfaceAccount<'info, TokenAccount>,
    /// Fee receiver on the quote side; owned by the config PDA, closed into sol_buffer.
    /// CHECK: may be closed between claims, so unchecked; the DBC program validates it.
    #[account(mut)]
    pub wsol_ata: UncheckedAccount<'info>,
    /// CHECK: pool vaults, validated by the DBC program against the pool.
    #[account(mut)]
    pub base_vault: UncheckedAccount<'info>,
    /// CHECK: pool vault.
    #[account(mut)]
    pub quote_vault: UncheckedAccount<'info>,
    /// CHECK: must be the canonical DBC program.
    #[account(address = DBC_PROGRAM)]
    pub dbc_program: UncheckedAccount<'info>,
    /// CHECK: the DBC pool authority constant; read-only, pinned by address.
    #[account(address = DBC_POOL_AUTHORITY)]
    pub dbc_pool_authority: UncheckedAccount<'info>,
    /// CHECK: DBC event authority.
    pub dbc_event_authority: UncheckedAccount<'info>,
    /// CHECK: protocol-owned SOL buffer (fixed-seed PDA of this program).
    #[account(mut, seeds = [SOL_BUFFER_SEED], bump)]
    pub sol_buffer: UncheckedAccount<'info>,
    pub fair_token_program: Interface<'info, TokenInterface>,
    pub wsol_token_program: Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
    #[account(mut)]
    pub payer: Signer<'info>,
}

#[derive(Accounts)]
pub struct ClaimTokenCurveFee<'info> {
    #[account(seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    pub token_mint: InterfaceAccount<'info, Mint>,
    #[account(
        mut,
        seeds = [TOKEN_CFG_SEED, token_mint.key().as_ref()],
        bump = token_config.bump,
        constraint = token_config.mint == token_mint.key() @ FlpError::BadConfig
    )]
    pub token_config: Account<'info, TokenConfig>,
    pub wsol_mint: InterfaceAccount<'info, Mint>,
    /// CHECK: the token's fee ATA owned by `token_config`; DBC validates it.
    #[account(mut)]
    pub token_ata: UncheckedAccount<'info>,
    /// CHECK: the quote fee ATA owned by `token_config`; may be closed between claims.
    #[account(mut)]
    pub wsol_ata: UncheckedAccount<'info>,
    /// CHECK: pool vaults, validated by the DBC program against the pool.
    #[account(mut)]
    pub token_base_vault: UncheckedAccount<'info>,
    /// CHECK: pool vault, validated by the DBC program.
    #[account(mut)]
    pub token_quote_vault: UncheckedAccount<'info>,
    /// CHECK: the token's bonding curve; must match `token_config.dbc_pool`.
    #[account(mut)]
    pub dbc_pool: UncheckedAccount<'info>,
    /// CHECK: must be the canonical DBC program.
    #[account(address = DBC_PROGRAM)]
    pub dbc_program: UncheckedAccount<'info>,
    /// CHECK: the DBC pool authority constant; read-only, pinned by address.
    #[account(address = DBC_POOL_AUTHORITY)]
    pub dbc_pool_authority: UncheckedAccount<'info>,
    /// CHECK: DBC event authority.
    pub dbc_event_authority: UncheckedAccount<'info>,
    /// CHECK: protocol-owned SOL buffer.
    #[account(mut, seeds = [SOL_BUFFER_SEED], bump)]
    pub sol_buffer: UncheckedAccount<'info>,
    /// CHECK: burn leg buffer; consumed by `burn_fair_from_buyback`.
    #[account(mut, seeds = [BUYBACK_BUFFER_SEED], bump)]
    pub buyback_buffer: UncheckedAccount<'info>,
    /// CHECK: operations vault.
    #[account(mut, seeds = [OPS_VAULT_SEED], bump = config.ops_vault_bump)]
    pub ops_vault: UncheckedAccount<'info>,
    /// CHECK: FAIR liquidity vault; receives the 85% leg when `token_config.tax_dest = 1`.
    #[account(mut, seeds = [LIQ_VAULT_SEED], bump = config.liq_vault_bump)]
    pub liq_vault: UncheckedAccount<'info>,
    /// CHECK: the token creator's wallet; must equal `token_config.creator`.
    #[account(mut)]
    pub creator_wallet: UncheckedAccount<'info>,
    pub token_base_program: Interface<'info, TokenInterface>,
    pub wsol_token_program: Interface<'info, TokenInterface>,
    pub system_program: Program<'info, System>,
    #[account(mut)]
    pub payer: Signer<'info>,
    /// Optional one-shot fee route (decision 2): when present, the 85% leg goes to
    /// `fee_route.dest` instead of the creator wallet / liquidity vault.
    #[account(seeds = [FEE_ROUTE_SEED, token_mint.key().as_ref()], bump)]
    pub fee_route: Option<Account<'info, FeeRoute>>,
    /// CHECK: must equal `fee_route.dest` when `fee_route` is present; checked in handler.
    #[account(mut)]
    pub fee_dest: Option<UncheckedAccount<'info>>,
}

#[derive(Accounts)]
pub struct ClaimTokenPoolFee<'info> {
    #[account(seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    pub token_mint: InterfaceAccount<'info, Mint>,
    #[account(
        mut,
        seeds = [TOKEN_CFG_SEED, token_mint.key().as_ref()],
        bump = token_config.bump,
        constraint = token_config.mint == token_mint.key() @ FlpError::BadConfig
    )]
    pub token_config: Account<'info, TokenConfig>,
    pub wsol_mint: InterfaceAccount<'info, Mint>,
    /// CHECK: DAMM v2 pool of this token; must equal token_config.pool (checked in handler).
    #[account(mut)]
    pub pool: UncheckedAccount<'info>,
    /// CHECK: derived by the DAMM program.
    pub damm_pool_authority: UncheckedAccount<'info>,
    /// CHECK: DAMM event authority.
    pub damm_event_authority: UncheckedAccount<'info>,
    /// CHECK: must equal config.cp_amm_program.
    #[account(address = config.cp_amm_program)]
    pub damm_program: UncheckedAccount<'info>,
    /// CHECK: the migrated position, owned by this token's token_config PDA.
    #[account(mut)]
    pub position: UncheckedAccount<'info>,
    /// CHECK: position NFT account; the AMM validates its owner against `position`.
    #[account(mut)]
    pub position_nft_account: UncheckedAccount<'info>,
    /// CHECK: pool vault.
    #[account(mut)]
    pub token_a_vault: UncheckedAccount<'info>,
    /// CHECK: pool vault.
    #[account(mut)]
    pub token_b_vault: UncheckedAccount<'info>,
    /// The token side of the fee: this token's ATA, owned by token_config.
    #[account(mut, token::mint = token_mint, token::authority = token_config)]
    pub pair_ata: InterfaceAccount<'info, TokenAccount>,
    /// CHECK: the fee WSOL ATA owned by token_config; may be closed between claims.
    #[account(mut)]
    pub wsol_ata: UncheckedAccount<'info>,
    /// CHECK: protocol-owned SOL buffer.
    #[account(mut, seeds = [SOL_BUFFER_SEED], bump)]
    pub sol_buffer: UncheckedAccount<'info>,
    /// CHECK: burn leg buffer, consumed by `burn_fair_from_buyback`.
    #[account(mut, seeds = [BUYBACK_BUFFER_SEED], bump)]
    pub buyback_buffer: UncheckedAccount<'info>,
    /// CHECK: FAIR liquidity vault; the 5% leg lands here, never in operations.
    #[account(mut, seeds = [LIQ_VAULT_SEED], bump = config.liq_vault_bump)]
    pub liq_vault: UncheckedAccount<'info>,
    /// CHECK: the token creator's wallet; must equal `token_config.creator`.
    #[account(mut)]
    pub creator_wallet: UncheckedAccount<'info>,
    pub token_program: Interface<'info, TokenInterface>,
    pub wsol_token_program: Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
    #[account(mut)]
    pub payer: Signer<'info>,
    /// Optional one-shot fee route (decision 2): when present, the 85% leg goes to
    /// `fee_route.dest` instead of the creator wallet / liquidity vault.
    #[account(seeds = [FEE_ROUTE_SEED, token_mint.key().as_ref()], bump)]
    pub fee_route: Option<Account<'info, FeeRoute>>,
    /// CHECK: must equal `fee_route.dest` when `fee_route` is present; checked in handler.
    #[account(mut)]
    pub fee_dest: Option<UncheckedAccount<'info>>,
}

#[derive(Accounts)]
pub struct SplitSolFees<'info> {
    #[account(seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    /// CHECK: protocol-owned SOL buffer.
    #[account(mut, seeds = [SOL_BUFFER_SEED], bump)]
    pub sol_buffer: UncheckedAccount<'info>,
    /// CHECK: burn leg buffer; consumed by `burn_fair_from_buyback`.
    #[account(mut, seeds = [BUYBACK_BUFFER_SEED], bump)]
    pub buyback_buffer: UncheckedAccount<'info>,
    /// CHECK: dividend vault.
    #[account(mut, seeds = [DIVIDEND_VAULT_SEED], bump = config.dividend_vault_bump)]
    pub dividend_vault: UncheckedAccount<'info>,
    /// CHECK: liquidity vault.
    #[account(mut, seeds = [LIQ_VAULT_SEED], bump = config.liq_vault_bump)]
    pub liq_vault: UncheckedAccount<'info>,
    /// CHECK: operations vault.
    #[account(mut, seeds = [OPS_VAULT_SEED], bump = config.ops_vault_bump)]
    pub ops_vault: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct PostDividendRoot<'info> {
    #[account(mut, seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    #[account(seeds = [DIVIDEND_AUTH_SEED], bump = dividend_auth.bump)]
    pub dividend_auth: Account<'info, DividendAuth>,
    /// Only the dividend authority (cold wallet / multisig) may post a round — not the
    /// keeper's distributor key, so a compromised keeper cannot forge a dividend root.
    #[account(mut, address = dividend_auth.authority)]
    pub dividend_authority: Signer<'info>,
    /// CHECK: lamport-only vault.
    #[account(seeds = [DIVIDEND_VAULT_SEED], bump = config.dividend_vault_bump)]
    pub dividend_vault: UncheckedAccount<'info>,
    #[account(
        init,
        payer = dividend_authority,
        space = 8 + DividendRound::INIT_SPACE,
        seeds = [b"round", config.dividend_round.to_le_bytes().as_ref()],
        bump
    )]
    pub round_state: Account<'info, DividendRound>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct SetDividendAuth<'info> {
    #[account(mut, seeds = [DIVIDEND_AUTH_SEED], bump = dividend_auth.bump)]
    pub dividend_auth: Account<'info, DividendAuth>,
    /// Must equal the current authority; checked in handler.
    #[account(mut)]
    pub current_authority: Signer<'info>,
}

#[derive(Accounts)]
#[instruction(amount: u64)]
pub struct ClaimDividend<'info> {
    #[account(mut, seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    #[account(mut, seeds = [DIVIDEND_VAULT_SEED], bump = config.dividend_vault_bump)]
    /// CHECK: lamport-only vault.
    pub dividend_vault: UncheckedAccount<'info>,
    #[account(mut, seeds = [b"round", round_state.round.to_le_bytes().as_ref()], bump)]
    pub round_state: Account<'info, DividendRound>,
    #[account(
        init,
        payer = claimant,
        space = 8 + ClaimRecord::INIT_SPACE,
        seeds = [b"claim", round_state.round.to_le_bytes().as_ref(), claimant.key().as_ref()],
        bump
    )]
    pub claim_record: Account<'info, ClaimRecord>,
    #[account(mut)]
    pub claimant: Signer<'info>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct ClaimDevVested<'info> {
    #[account(mut, seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(mut, address = config.fair_mint)]
    pub fair_mint: InterfaceAccount<'info, Mint>,
    /// CHECK: lamport-only FAIR dev allocation vault.
    #[account(seeds = [DEV_VAULT_SEED], bump)]
    pub dev_vault: UncheckedAccount<'info>,
    #[account(
        mut,
        associated_token::mint = fair_mint,
        associated_token::authority = dev_vault,
        associated_token::token_program = token_program
    )]
    pub dev_ata: InterfaceAccount<'info, TokenAccount>,
    /// CHECK: only used as the immutable ATA owner; must match Config.
    #[account(address = config.dev_beneficiary)]
    pub dev_beneficiary: UncheckedAccount<'info>,
    /// Created automatically for the immutable beneficiary; the caller only pays rent.
    #[account(
        init_if_needed,
        payer = payer,
        associated_token::mint = fair_mint,
        associated_token::authority = dev_beneficiary,
        associated_token::token_program = token_program
    )]
    pub beneficiary_ata: InterfaceAccount<'info, TokenAccount>,
    pub token_program: Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct WithdrawOps<'info> {
    #[account(seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    /// CHECK: program-owned lamport vault (0 data, owner = this program).
    #[account(mut, seeds = [OPS_VAULT_SEED], bump = config.ops_vault_bump)]
    pub ops_vault: UncheckedAccount<'info>,
    /// CHECK: must equal `config.ops_dest`; enforced in the handler.
    #[account(mut)]
    pub ops_dest: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct SetThreshold<'info> {
    #[account(mut, seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    /// Must equal `config.distributor`; checked in the handler.
    pub distributor: Signer<'info>,
}

#[derive(Accounts)]
pub struct SetTokenFeeRoute<'info> {
    #[account(mut)]
    pub creator: Signer<'info>,
    #[account(
        seeds = [TOKEN_CFG_SEED, token_config.mint.as_ref()],
        bump = token_config.bump
    )]
    pub token_config: Account<'info, TokenConfig>,
    #[account(
        init,
        payer = creator,
        space = 8 + FeeRoute::INIT_SPACE,
        seeds = [FEE_ROUTE_SEED, token_config.mint.as_ref()],
        bump
    )]
    pub fee_route: Account<'info, FeeRoute>,
    /// CHECK: owner != system program and rent-funded; validated in the handler.
    pub dest: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct SetTreasury<'info> {
    #[account(mut, seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    /// Must equal the current ops_dest (kind 0) or distributor (kind 1); checked in handler.
    #[account(mut)]
    pub current_holder: Signer<'info>,
}


#[derive(Accounts)]
pub struct ClaimPoolFee<'info> {
    /// Pays rent when the temporary WSOL account is recreated after a previous close.
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    pub fair_mint: InterfaceAccount<'info, Mint>,
    pub wsol_mint: InterfaceAccount<'info, Mint>,
    /// CHECK: position owned by the config PDA (which holds the NFT).
    #[account(mut)]
    pub position: UncheckedAccount<'info>,
    /// CHECK: NFT token account of the config PDA.
    pub position_nft_account: UncheckedAccount<'info>,
    #[account(mut, token::mint = fair_mint, token::authority = config)]
    pub pair_ata: InterfaceAccount<'info, TokenAccount>,
    /// CHECK: WSOL ATA owned by the config PDA; may be closed, so unchecked.
    #[account(mut)]
    pub wsol_ata: UncheckedAccount<'info>,
    /// CHECK: pool vault.
    #[account(mut)]
    pub token_a_vault: UncheckedAccount<'info>,
    /// CHECK: pool vault.
    #[account(mut)]
    pub token_b_vault: UncheckedAccount<'info>,
    /// CHECK: DAMM v2 pool.
    #[account(mut, address = config.fair_pool)]  // ClaimPoolFee
    pub pool: UncheckedAccount<'info>,
    /// CHECK: derived by the DAMM program.
    pub damm_pool_authority: UncheckedAccount<'info>,
    /// CHECK: DAMM event authority.
    pub damm_event_authority: UncheckedAccount<'info>,
    /// CHECK: must equal config.cp_amm_program.
    #[account(address = config.cp_amm_program)]
    pub damm_program: UncheckedAccount<'info>,
    /// CHECK: lamport vault, gets the SOL fees.
    #[account(mut, seeds = [SOL_BUFFER_SEED], bump)]
    pub sol_buffer: UncheckedAccount<'info>,
    pub fair_token_program: Interface<'info, TokenInterface>,
    pub wsol_token_program: Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct AutoAddLiquidity<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    /// Only the distributor may move SOL out of the buffer into the pool: the buy half is
    /// an irreversibly locked market order, so an open door here would let anyone pick the
    /// price. The keeper holds this key and fires on its own schedule.
    #[account(address = config.distributor)]
    pub distributor: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    pub fair_mint: InterfaceAccount<'info, Mint>,
    pub wsol_mint: InterfaceAccount<'info, Mint>,
    /// CHECK: DAMM v2 pool.
    #[account(mut, address = config.fair_pool)]  // AutoAddLiquidity
    pub pool: UncheckedAccount<'info>,
    /// CHECK: derived by the DAMM program.
    pub damm_pool_authority: UncheckedAccount<'info>,
    /// CHECK: DAMM event authority.
    pub damm_event_authority: UncheckedAccount<'info>,
    /// CHECK: must equal config.cp_amm_program.
    #[account(address = config.cp_amm_program)]
    pub damm_program: UncheckedAccount<'info>,
    /// CHECK: new position PDA, created by the DAMM program.
    #[account(mut)]
    pub position: UncheckedAccount<'info>,
    /// NFT mint for the new position; must be a signer of the outer transaction.
    #[account(mut)]
    pub position_nft_mint: Signer<'info>,
    /// CHECK: NFT account owned by the config PDA.
    #[account(mut)]
    pub position_nft_account: UncheckedAccount<'info>,
    /// CHECK: pool vault.
    #[account(mut)]
    pub token_a_vault: UncheckedAccount<'info>,
    /// CHECK: pool vault.
    #[account(mut)]
    pub token_b_vault: UncheckedAccount<'info>,
    /// CHECK: WSOL ATA owned by the config PDA; created idempotently when missing.
    #[account(mut)]
    pub wsol_ata: UncheckedAccount<'info>,
    #[account(mut, token::mint = fair_mint, token::authority = config)]
    pub pair_ata: InterfaceAccount<'info, TokenAccount>,
    /// CHECK: liquidity vault PDA — owns the retained pair-reserve bucket created by
    /// `split_fees`; the merge step at the top of the instruction signs with its seeds.
    #[account(mut, seeds = [LIQ_VAULT_SEED], bump = config.liq_vault_bump)]
    pub liq_vault: UncheckedAccount<'info>,
    #[account(mut, associated_token::mint = fair_mint, associated_token::authority = liq_vault, associated_token::token_program = fair_token_program)]
    pub liq_pair_ata: InterfaceAccount<'info, TokenAccount>,
    /// CHECK: lamport vault, funds the top-up.
    #[account(mut, seeds = [SOL_BUFFER_SEED], bump)]
    pub sol_buffer: UncheckedAccount<'info>,    pub fair_token_program: Interface<'info, TokenInterface>,
    pub wsol_token_program: Interface<'info, TokenInterface>,
    /// Classic token program used for the position NFT.
    pub nft_token_program: Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
    #[account(
        init_if_needed,
        payer = payer,
        space = 8 + LiqGuard::INIT_SPACE,
        seeds = [LIQ_GUARD_SEED],
        bump
    )]
    pub liq_guard: Account<'info, LiqGuard>,
    pub clock: Sysvar<'info, Clock>,
}

// ---------------------------------------------------------------- validation helpers

fn validate_dbc_curve(
    dbc_config: &UncheckedAccount,
    dbc_pool: &UncheckedAccount,
    expected_mint: &Pubkey,
    expected_creator: &Pubkey,
) -> Result<()> {
    require!(dbc_config.owner == &DBC_PROGRAM, FlpError::BadConfig);
    require!(dbc_pool.owner == &DBC_PROGRAM, FlpError::BadConfig);
    // Meteora getFirstKey/getSecondKey: descending raw-byte order.
    let (first, second) = if WSOL_MINT.as_ref() > expected_mint.as_ref() {
        (WSOL_MINT, *expected_mint)
    } else {
        (*expected_mint, WSOL_MINT)
    };
    let (expected_pool, _) = Pubkey::find_program_address(
        &[b"pool", dbc_config.key().as_ref(), first.as_ref(), second.as_ref()],
        &DBC_PROGRAM,
    );
    require_keys_eq!(dbc_pool.key(), expected_pool, FlpError::BadConfig);
    let data = dbc_pool.try_borrow_data()?;
    require!(data.len() >= DBC_POOL_BASE_MINT_OFFSET + 32, FlpError::BadConfig);
    require_keys_eq!(pubkey_at(&data, DBC_POOL_CONFIG_OFFSET)?, dbc_config.key(), FlpError::BadConfig);
    require_keys_eq!(pubkey_at(&data, DBC_POOL_BASE_MINT_OFFSET)?, *expected_mint, FlpError::BadConfig);
    require_keys_eq!(pubkey_at(&data, DBC_POOL_CREATOR_OFFSET)?, *expected_creator, FlpError::BadConfig);
    Ok(())
}

fn validate_damm_pool(
    config: &Account<Config>,
    token_config: &Account<TokenConfig>,
    pool: &UncheckedAccount,
) -> Result<()> {
    require!(token_config.dbc_pool != Pubkey::default(), FlpError::BadConfig);
    require!(pool.owner == &config.cp_amm_program, FlpError::BadConfig);
    let (first, second) = if token_config.mint.as_ref() > WSOL_MINT.as_ref() {
        (token_config.mint, WSOL_MINT)
    } else {
        (WSOL_MINT, token_config.mint)
    };
    let (expected_pool, _) = Pubkey::find_program_address(
        &[b"pool", DAMM_MIGRATION_CONFIG.as_ref(), first.as_ref(), second.as_ref()],
        &config.cp_amm_program,
    );
    require_keys_eq!(pool.key(), expected_pool, FlpError::BadConfig);
    let data = pool.try_borrow_data()?;
    require!(data.len() > DAMM_POOL_COLLECT_FEE_MODE_OFFSET, FlpError::BadConfig);
    require_keys_eq!(pubkey_at(&data, DAMM_POOL_TOKEN_A_MINT_OFFSET)?, token_config.mint, FlpError::BadConfig);
    require_keys_eq!(pubkey_at(&data, DAMM_POOL_TOKEN_A_MINT_OFFSET + 32)?, WSOL_MINT, FlpError::BadConfig);
    require!(data[DAMM_POOL_COLLECT_FEE_MODE_OFFSET] == 1, FlpError::BadConfig); // OnlyB / WSOL
    require!(data.len() >= DAMM_POOL_CREATOR_OFFSET + 32, FlpError::BadConfig);
    // The canonical PDA alone is not enough: anyone can squat-initialize it before the
    // graduation migration runs. Only the DBC migration authority may be the creator.
    require_keys_eq!(
        pubkey_at(&data, DAMM_POOL_CREATOR_OFFSET)?,
        DBC_POOL_AUTHORITY,
        FlpError::BadConfig
    );
    Ok(())
}

fn read_u64le(data: &[u8], offset: usize) -> Result<u64> {
    let bytes: [u8; 8] = data
        .get(offset..offset + 8)
        .ok_or(FlpError::BadConfig)?
        .try_into()
        .map_err(|_| FlpError::BadConfig)?;
    Ok(u64::from_le_bytes(bytes))
}

// ---------------------------------------------------------------- merkle

fn dividend_leaf(round: u64, claimant: Pubkey, amount: u64) -> [u8; 32] {
    hashv(&[
        &round.to_le_bytes(),
        claimant.as_ref(),
        &amount.to_le_bytes(),
    ])
    .to_bytes()
}

fn hash_pair(a: &[u8; 32], b: &[u8; 32]) -> [u8; 32] {
    let (l, r) = if a <= b { (a, b) } else { (b, a) };
    hashv(&[l, r]).to_bytes()
}

fn verify_proof(proof: &[[u8; 32]], root: [u8; 32], leaf: [u8; 32]) -> bool {
    let mut node = leaf;
    for p in proof.iter() {
        node = hash_pair(&node, p);
    }
    node == root
}

#[derive(Accounts)]
pub struct BurnFairFromBuyback<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    /// Mutable: burning reduces the supply.
    #[account(mut, address = config.fair_mint)]
    pub fair_mint: InterfaceAccount<'info, Mint>,
    pub wsol_mint: InterfaceAccount<'info, Mint>,
    #[account(mut, token::mint = fair_mint, token::authority = config)]
    pub fair_ata: InterfaceAccount<'info, TokenAccount>,
    /// CHECK: WSOL ATA of the config PDA; recreated idempotently when closed.
    #[account(mut)]
    pub wsol_ata: UncheckedAccount<'info>,
    /// CHECK: system-owned buffer holding the parked buyback SOL.
    #[account(mut, seeds = [BUYBACK_BUFFER_SEED], bump)]
    pub buyback_buffer: UncheckedAccount<'info>,
    /// CHECK: DAMM v2 FAIR/WSOL pool.
    #[account(mut, address = config.fair_pool)]
    pub pool: UncheckedAccount<'info>,
    /// CHECK: derived by the DAMM program.
    pub damm_pool_authority: UncheckedAccount<'info>,
    /// CHECK: FAIR vault of the pool.
    #[account(mut)]
    pub token_a_vault: UncheckedAccount<'info>,
    /// CHECK: WSOL vault of the pool.
    #[account(mut)]
    pub token_b_vault: UncheckedAccount<'info>,
    /// CHECK: DAMM event authority.
    pub damm_event_authority: UncheckedAccount<'info>,
    /// CHECK: must equal config.cp_amm_program.
    #[account(address = config.cp_amm_program)]
    pub damm_program: UncheckedAccount<'info>,
    pub fair_token_program: Interface<'info, TokenInterface>,
    pub wsol_token_program: Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

// ---------------------------------------------------------------- errors
#[error_code]
pub enum FlpError {
    #[msg("Nothing to split in the tax account")]
    NothingToSplit,
    #[msg("Math overflow")]
    MathOverflow,
    #[msg("Harvest failed")]
    HarvestFailed,
    #[msg("Dividend vault balance below the 20 SOL floor")]
    BelowDividendThreshold,
    #[msg("Dividend vault balance is short")]
    InsufficientVault,
    #[msg("This round has paid out its full amount")]
    RoundExhausted,
    #[msg("Invalid merkle proof")]
    BadProof,
    #[msg("Liquidity buffer is below threshold plus requested top-up")]
    BelowLiqTopupThreshold,
    #[msg("tax_dest must be 0 (creator) or 1 (FAIR liquidity); the FeeRoute exit is set separately")]
    BadTaxDest,
    #[msg("Rejected config parameters (default pubkey or non-canonical AMM)")]
    BadConfig,
    #[msg("Swap output below the caller's minimum")]
    SlippageExceeded,
    #[msg("Liquidity top-up exceeds the per-call SOL cap")]
    TopupCapExceeded,
    #[msg("Liquidity top-up fired inside the cooldown window")]
    TopupCooldown,
    Unauthorized,
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    #[test]
    fn dbc_quote_reserve_offset_matches_pool_state() {
        assert_eq!(8 + 64 + 5 * 32 + 8, DBC_POOL_QUOTE_RESERVE_OFFSET);
        assert_eq!(72, DBC_POOL_CONFIG_OFFSET);
        assert_eq!(104, DBC_POOL_CREATOR_OFFSET);
        assert_eq!(136, DBC_POOL_BASE_MINT_OFFSET);
    }

    #[test]
    fn dbc_pda_matches_locked_typescript_sdk_vector() {
        let mint: Pubkey = "GNoQQpRDRstoAtRehm5FTCpoKpyEZoFGP4o11VXRxAon".parse().unwrap();
        let config: Pubkey = "3kE7DApuLZs6yR6L3aHjQRwNuJ3YYnoNNLznyJXE29GK".parse().unwrap();
        let (first, second) = if WSOL_MINT.as_ref() > mint.as_ref() {
            (WSOL_MINT, mint)
        } else {
            (mint, WSOL_MINT)
        };
        let (derived, _) = Pubkey::find_program_address(
            &[b"pool", config.as_ref(), first.as_ref(), second.as_ref()],
            &DBC_PROGRAM,
        );
        assert_eq!("8PtGTr6BCkBrWVMafDcygLF8SbYd2SqqszkpCQqVZBqV", derived.to_string());
    }

    #[test]
    fn damm_pda_matches_locked_typescript_sdk_vector() {
        let mint: Pubkey = "GNoQQpRDRstoAtRehm5FTCpoKpyEZoFGP4o11VXRxAon".parse().unwrap();
        let config: Pubkey = "A8gMrEPJkacWkcb3DGwtJwTe16HktSEfvwtuDh2MCtck".parse().unwrap();
        let cp_amm: Pubkey = "cpamdpZCGKUy5JxQXB4dcpGPiikHawvSWAd6mEn1sGG".parse().unwrap();
        let (first, second) = if mint.as_ref() > WSOL_MINT.as_ref() {
            (mint, WSOL_MINT)
        } else {
            (WSOL_MINT, mint)
        };
        let (derived, _) = Pubkey::find_program_address(
            &[b"pool", config.as_ref(), first.as_ref(), second.as_ref()],
            &cp_amm,
        );
        assert_eq!("HRbh95gjvMrWscJbgtv7n9L1n2QSE1BupDBTAXu8k6NC", derived.to_string());
    }

    #[test]
    fn damm_only_b_offset_matches_pool_state() {
        let after_mints_and_vaults = DAMM_POOL_TOKEN_A_MINT_OFFSET + 5 * 32;
        let collect_fee_mode = after_mints_and_vaults
            + 32       // padding_0
            + 16       // liquidity
            + 16       // padding_1
            + 3 * 8    // protocol_a_fee, protocol_b_fee, dead_liquidity_fee_checkpoint
            + 8        // padding_2
            + 3 * 16   // sqrt_min_price, sqrt_max_price, sqrt_price
            + 8        // activation_point
            + 4;       // activation_type, pool_status, token_a_flag, token_b_flag
        assert_eq!(484, collect_fee_mode);
        assert_eq!(DAMM_POOL_COLLECT_FEE_MODE_OFFSET, collect_fee_mode);
        // creator sits after collect_fee_mode + pool_type + fee_version + padding3,
        // fee_a/fee_b_per_liquidity (2*32), permanent_lock_liquidity (16), metrics (80).
        assert_eq!(648, collect_fee_mode + 4 + 64 + 16 + 80);
        assert_eq!(DAMM_POOL_CREATOR_OFFSET, collect_fee_mode + 4 + 64 + 16 + 80);
    }
}
