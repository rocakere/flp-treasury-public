# flp-treasury

FLP 协议的链上钱库：收税、分账、分红、加池锁 LP。

## 已实现（可编译，`flp_treasury.so` 已生成）

| 指令 | 作用 |
|---|---|
| `initialize_config` | 一次性写入 FAIR mint、分红金库/运营金库/加池金库 PDA、PDA 部署的 cp-amm 程序与 FAIR 池地址、累计加池计数 |
| `harvest` | 扫 Token-2022 withheld（`remaining_accounts` 传源账户，一次可传多只），把税扫进税库 ATA |
| `split_fees` | 按 40/30/20/10 拆：40 直接 `Burn` 减总量；30 进分红变现桶；20 拆两半（一半变现桶、一半留存本币侧）；10 进运营 |
| `post_dividend_root` | 分销商写入当轮 merkle root + 金额，链上强制金库 ≥ 20 SOL 才能开轮 |
| `claim_dividend` | 持有人凭 merkle 证明领 SOL，ClaimRecord PDA 防重复领，未领余额留在金库滚入下一轮 |
| `swap_bucket_to_sol` | 把某个分账桶里的 FAIR 卖进 FAIR/WSOL 池（cp-amm `Swap` CPI，PDA 签名），成交后 `close_account` 把 WSOL 账户连同租金一起倒进对应金库：桶 0→分红金库、1→加池金库、2→运营金库；下次交易前用 ATA idempotent 自动重建 |
| `claim_pool_fee` | 以持有 NFT 的 config PDA 身份调 cp-amm `ClaimPositionFee`，WSOL 侧（0.25% 中的 80%）关户直接进加池金库，FAIR 侧并入加池用的本币储备 |
| `auto_add_liquidity` | 金库 SOL ≥ 20 且再转出后仍达标 → 包 SOL 成 WSOL → `create_position`（NFT 直接铸给 config PDA）→ `add_liquidity`（FAIR 取本币储备、WSOL 取包好的 SOL）→ `permanent_lock_position`（100% 锁死）；实际消耗的 FAIR 累加进 `fair_added_to_pools`，超 5 亿直接报 `CapReached` |

依赖 `meteora-damm-rust-sdk 0.1`（Codama 生成的 cp-amm 指令构造器），指令用宏 `conv_ix!` 转成 anchor 的 `Instruction`，不依赖两套 crate 版本合一。

硬编码常量（无管理员入口）：
- `BPS_BURN/DIVIDEND/LIQUIDITY/OPS = 4000/3000/2000/1000`
- 流动性档对半：`LIQUIDITY_VAULT_SIDE = 5000`
- 分红门槛 `20 SOL`，加池门槛 `20 SOL`，`FAIR_ADD_CAP = 500,000,000`（4.5 亿储备计入）

## 部署状态

已部署到本地验证器（`http://127.0.0.1:8899`）：
- Program ID `3uvGiB1BshLcuLBtGk6bJceYGoYruPo3mxLs39tc4vGT`
- 最新升级签名 `ViVHn9GE6vdzk6GAzauUJFifPJRvbSvfJhPaKh45YMNJFu4xUvojg6pfsPoBLiVt7EGYmdZ6p52vSr4Vq44wwkv`
- `initialize_config` 会顺手用 `create_account` 建出三个金库（owner = 程序，space 0，各预存 890,880 lamports 租金）

## 待接（下一步）

1. 新币 85/10/5 模块：每个发射币一个 `TokenConfig` PDA（记录创作者、加池金库、累计计数），`settle_creator` / `buyback_burn` / `fund_liquidity_vault`
2. 本地全链路联调脚本：收税→分账→卖 SOL→分红→加池→锁 LP→领池费，逐笔出 tx

## 构建

```bash
cd /mnt/d/flpwe3/flp-treasury
source ~/.cargo/env
anchor build     # 产物 target/deploy/flp_treasury.so + target/idl/flp_treasury.json
```

Program id（本地）：`3uvGiB1BshLcuLBtGk6bJceYGoYruPo3mxLs39tc4vGT`
