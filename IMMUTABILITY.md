# FAIR · 不可变性与权限清单（IMMUTABILITY）

> 本文件是 `flp-treasury` 程序的"不可变承诺"清单，用于审计、社区核验与白皮书引用。
> 结论先行：**本程序没有任何修改参数、暂停、迁移、代理升级或关闭账户的指令；上线时升级权将被烧毁。**

---

## 一、三条不可变承诺

| # | 承诺 | 如何兑现 | 可验证方式 |
|---|---|---|---|
| 1 | 规则不可改 | 所有比例（40/30/20/10、85/10/5）与上限（5 亿 FAIR 加池、dev 释放曲线）都是编译期 `const`；**仅两个触发阈值与三个收款地址可变**，且各自有签名门槛（见第五节） | 源码 + `grep` 证据（本文第四节）+ 第五节可变面清单 |
| 2 | 程序不可换 | 上线后执行 `solana program set-upgrade-authority --final`，升级权置 `None` | `solana program show` 显示 `Authority: none` |
| 3 | 资金不可被挪用 | 所有金库都是程序拥有的 PDA，接收方与金额由 `seeds` 和常量固定，任意人可调用但不能改去向 | 逐条看本文第三节 |

不存在的东西（明确声明，避免"隐藏开关"质疑）：

- 无 `set_*` 参数指令（无改税率、无改阈值、无改金库地址）
- 无 `pause` / `unpause`（合约内无暂停位，也不存在能设它的账户）
- 无 `close` / `close_account`（除 4 处临时 WSOL 账户外，任何 config / 金库 / 桶账户都没有关闭指令）
- 无 `migrate` / `realloc` / 版本号迁移指令
- 无代理程序（无 `set_program_id`、无 CPI 转发入口）
- 无白名单 / 黑名单 / 增发 / 冻结权限

---

## 二、写死的常量（源码 `programs/flp-treasury/src/lib.rs`）

### 2.1 0.5% 收在交易端，不转账端（本轮定稿）

- **没有 Token-2022 TransferFeeConfig**：任何 mint 都不带转账税。钱包互转、OTC、CEX 充值/提现一律 0 费。
- 0.5% 由 **DBC 曲线费**（曲线阶段）与 **DAMM v2 池费**（迁移后）收取，全部以 **SOL** 结算。
- 费率写死在 DBC config 里（`baseFeeBps = 100`，`creatorTradingFeePercentage = 100`，`dynamicFeeEnabled = false`），没有任何 update / set 指令能改。
- 领取入口只有两条：`claim_curve_fee`（母币曲线）与 `claim_pool_fee`（母币 DAMM 池），子币对应 `claim_token_curve_fee`。三条都是 **permissionless**，但签名方只能是 **config PDA / token_config PDA**，admin 私钥实测拿不走（`claimPartnerTradingFee` 与 `claimCreatorTradingFee` 都被 `Unauthorized` 拒绝）。

### 2.2 FAIR 母币 0.5%：固定 40 / 30 / 20 / 10

| 常量 | 值 | 含义 |
|---|---|---|
| `BPS_BURN` | `4000` | 40% → 销毁（先买成 FAIR 再 burn，真实市场买入） |
| `BPS_DIVIDEND` | `3000` | 30% → 持币者分红金库 |
| `BPS_LIQUIDITY` | `2000` | 20% → 加池金库 |
| `BPS_OPS` | `1000` | 10% → 运营金库 |

### 2.3 通过协议发射的新币 0.5%：固定 85 / 10 / 5（同样全 SOL）

| 常量 | 值 | 含义 |
|---|---|---|
| `BPS_TO_BURN` | `1000` | 10% → 进母币销毁池 `buyback_buffer` |
| `BPS_TO_LIQ` | `500` | 5% → 进全局运营金库 `ops_vault` |
| 余量（`10000 - 1000 - 500`） | `8500` | **85%** → 币的创作者（`tax_dest = 1` 时创作者自愿放弃，85% 并入 FAIR 加池金库） |

> 三条腿在 `claim_token_curve_fee` 同一笔里直接落到三个固定账户，不再有"先归集再卖币"的中间态。


### 2.3 阈值与上限

| 常量 | 值 | 含义 |
|---|---|---|
| `DIVIDEND_THRESHOLD_LAMPORTS` | `20_000_000_000` | 分红金库满 20 SOL 才允许开一轮，**与时间无关** |
| `LIQ_TOPUP_THRESHOLD_LAMPORTS` | `20_000_000_000` | 加池金库满 20 SOL 才触发加池 |
| `FAIR_ADD_CAP_TOKENS` | `500_000_000` | 加池累计消耗 FAIR 的上限 5 亿枚（总量一半），到顶后剩余改投销毁 |
| `RENT_MIN_LAMPORTS` | `890_880` | 分红金库保留的最小租金，防账户被清空 |

### 2.4 PDA 种子（地址由程序推导，不可替换）

`config` · `stats` · `dividend_vault` · `ops_vault` · `liq_vault` · `sol_buffer` · `token_cfg`（按 mint 派生）· `buyback_buffer` · `round`（按轮次派生）· `claim`（按轮次 + 地址派生）。

---

## 三、19 条指令的权限校验

| # | 指令 | 需要签名 | 能改变什么 | 不能做什么 |
|---|---|---|---|---|
| 1 | `initialize_config` | `CONFIG_INIT_AUTHORITY`（编译期常量） | 一次性写入 config（fair mint / distributor / AMM 程序 / 池地址 / dev 受益人 / ops 地址） | 别人调用直接 `Unauthorized`；PDA 只能建一次；写入后无修改指令 |
| 2 | `init_sol_buffer` | payer | 补建 SOL 缓冲 PDA | 只建空账户，不写业务状态 |
| 3 | `init_stats` | payer | 一次性建统计账户 | 只能建一次 |
| 4 | `record_launch` | `distributor` | 在 `PlatformStats` 上累加发币数与众筹额 | 不能改比例、改金库、改 config |
| 5 | `init_token_config` | payer + creator | 一次性写入某 mint 的 `creator` / `tax_dest`（`fee_bps`、`max_fee` 固定为 0） | 每 mint 只能建一次；无修改指令 |
| 6 | `set_fair_curve` | `distributor` | 一次性把母币的 `dbc_config` / `dbc_pool` pin 进 config | 只能写一次；两账户 owner 必须是 DBC 程序 |
| 7 | `set_token_curve` | `distributor` | 一次性把某新币的曲线 pin 进 `token_cfg` | 只能写一次；两账户 owner 必须是 DBC 程序 |
| 8 | `set_token_pool` | `distributor` | 一次性把某新币迁移后的 DAMM 池写进 `token_cfg.pool` | 只能写一次；池 owner 必须是 `config.cp_amm_program` |
| 9 | `claim_curve_fee` | 无（permissionless，签名方是 config PDA） | 领母币曲线 creator 费 → WSOL close 进 `sol_buffer` | 收款只能是 config 的 ATA；曲线被 `config.dbc_pool` 钉死；任何钱包都签不出来 |
| 10 | `claim_pool_fee` | 无（签名方是 config PDA） | 领母币 DAMM 池费 → `sol_buffer` | position 由 config PDA 持有；`pool` 被 `config.fair_pool` 钉死 |
| 11 | `claim_token_curve_fee` | 无（签名方是 token_config PDA） | 领新币曲线费并按 85/10/5 当场分账 | 曲线被 `token_cfg.dbc_pool` 钉死；接收方全部固定；`tax_dest=1` 时 85% 只能进 FAIR 加池金库 |
| 12 | `split_sol_fees` | 无 | 把 `sol_buffer` 按 40/30/20/10 拆进四个固定桶（先补租金下限） | 四个桶地址全部由 seeds 固定 |
| 13 | `post_dividend_root` | `distributor` | 写 merkle root 与金额，轮次 +1 | 不改金库余额、不铸币；必须满足 20 SOL 下限且金额 ≤ 金库余额 |
| 14 | `claim_dividend` | claimant | 按 proof 从分红金库领自己那一份 | 每轮每地址一次（`claim` PDA），超额或假证明失败 |
| 15 | `swap_bucket_to_sol` | 无 | 把某个桶的 FAIR 卖成 SOL | 收款地址固定；池被 `config.fair_pool` 钉死 |
| 16 | `auto_add_liquidity` | payer（付自己的交易费） | 用加池金库 SOL 按市价加池，LP 归 config PDA | 上限 500M FAIR 写死；不能改金额与去向 |
| 17 | `burn_fair_from_buyback` | 无 | 用回购桶 SOL 买 FAIR 并销毁 | 只能销毁，不能转给任何地址 |
| 18 | `claim_dev_vested` | 无（permissionless） | 按 180 天 cliff + 10×30 天释放 dev 预留给固定受益人 | 受益人写在 config，无修改指令；已领量记账，不可能超发 |
| 19 | `withdraw_ops` | 无 | 把 `ops_vault` 转到 `config.ops_dest`（留租金下限） | 目的地址 `require_keys_eq` 钉死，调用者换地址直接 `Unauthorized` |

关于池地址的三道锁：`swap_bucket_to_sol` / `claim_pool_fee` / `auto_add_liquidity` 的 `pool` 被 `address = config.fair_pool` 钉死；`claim_curve_fee` 的曲线被 `config.dbc_pool` 钉死；`claim_token_curve_fee` 的曲线被 `token_cfg.dbc_pool` 钉死。调用者传自己的池会在 Anchor 账户校验阶段失败，不会走到 DBC / DAMM。

> **程序没有任何 mint 权限**：不增发、不冻结、不改税率、不改元数据。母币与所有新币的 mint authority / freeze authority 都由 DBC 在 `createPool` 一笔内建成并置 null，程序侧连"补铸"的入口都不存在。


---

## 四、"参数不可被任意人改 / 无 upgrade / 无 close" 的证据

以下命令在任何一台装了源码的机器上都能复现（仓库根目录执行）：

```bash
# 1) 所有 set_* 都在同一交易里用 require_keys_eq! 卡死签名（无一个是 permissionless）
grep -n "pub fn set_" programs/flp-treasury/src/lib.rs      # 预期：8 条，全部在第五节列出
grep -n "require_keys_eq!" programs/flp-treasury/src/lib.rs  # 每条 set_* 上方都有对应门槛

# 2) 代码里不出现升级权相关逻辑（升级权属于 ProgramData，不在程序内）
grep -rn "set_upgrade_authority\|upgrade_authority" programs/flp-treasury/src/lib.rs   # 预期：无输出

# 3) 没有任何 close 指令；close_account 只出现在 4 处临时 WSOL 账户
grep -rn "close_account" programs/flp-treasury/src/lib.rs
# 预期：4 处，均作用于 mint = WSOL 的临时账户（费用领取后关闭，以防 lamport 滞留）

# 4) 没有迁移 / realloc / 版本升级入口
grep -rn "realloc\|migrate" programs/flp-treasury/src/lib.rs  # 预期：仅注释中的说明

# 5) 常数即规则：全部规则都以 const 形式出现
grep -n "pub const" programs/flp-treasury/src/lib.rs

# 6) 指令总数
grep -c "    pub fn " programs/flp-treasury/src/lib.rs        # 预期：27
```

链上侧证据（上线后任何人可查）：

```bash
solana program show <PROGRAM_ID>            # Upgrade Authority 必须显示 none
solana program dump <PROGRAM_ID> dump.so && sha256sum dump.so   # 与官方公布的 hash 对比
```

---

## 五、仅有的签名门槛与可变面

**`distributor`**：`record_launch`、`post_dividend_root`、`init_dividend_auth`（一次性写入分红签名权）、`auto_add_liquidity`、`sweep_liquidity`（加池到顶后的清算）、`set_token_pool`、`set_fair_curve`、`set_token_curve`、`set_liq_topup_threshold`、`set_dividend_threshold`，以及 kind 1 的 `set_treasury`（轮换 distributor 自身）。它**不能**改比例、不能改金库地址（只能换成"自己签名指定的新地址"）、不能增发、不能提走金库。

**现任持有者轮换（三个地址）**：

| 指令 | 谁签 | 改什么 |
|---|---|---|
| `set_treasury(0, dest)` | 当前 `ops_dest` | 运营收款地址（已定为 2/3 多签，支出须 2 人签名） |
| `set_treasury(1, dest)` | 当前 `distributor` | 记账员地址 |
| `set_dividend_auth(new)` | 当前 `dividend_auth.authority` | 分红签名者（与 keeper 热钥解耦） |

**两个触发阈值**（分红轮门槛、加池门槛）：`distributor` 可调，代码只要求 `> 0`，当前均为 20 SOL。这是运营弹性：分红轮的时间表可被推迟，但比例、金库去向与 5 亿加池上限不受影响。

**每币一次性 pin**（`set_token_fee_route` 由该币 creator 调用一次；曲线/池 pin 由 distributor 调用一次）：二次调用直接失败。曲线与迁移池另有两条**无签名孪生** `bind_token_curve` / `bind_token_pool`，供不持有 distributor 钥匙的发射者使用——它们必须先从 DBC／DAMM 账户数据里重新推导（owner 是 DBC 程序、config 匹配、base mint 是本币、creator 是本币 `token_config` PDA），核对通过后才写同一次性槽位，写不了任何别的字段。

另有一次性门槛：`initialize_config` 的 payer 必须等于编译期常量 `CONFIG_INIT_AUTHORITY`。这道锁只存在一次（config 只能建一次），作用是不让任何人抢在部署者之前把 config 初始化成自己的地址。**主网构建必须把这个常量换成 Ledger 部署者地址**，本地/测试构建用的是 `JAw2pu…`（`dev-amm` 场景）。

`distributor` 在 `initialize_config` 时一次性写入，可经 `set_treasury(1, …)` 由现任者轮换。它必须保持为 keeper 的单签热钥：`auto_add_liquidity` 与到顶清算 `sweep_liquidity` 都以 `address = config.distributor` 要求它实时签名，换成多签会让自动化停摆。因此它的风险面就是「可调两个阈值」，改不了比例、提不走金库。运营收款地址 `ops_dest` 则定为 2/3 多签（Squads v4），支出须 2 人签名，`withdraw_ops` 无签名门槛、只把余额推到该地址。

---

## 六、第三方如何十分钟内自证

1. 取官方公布的 `PROGRAM_ID`、源码 commit、`.so` 的 sha256。
2. `solana program show` → 确认 `Authority: none`（否则"不可变"不成立，直接质疑）。
3. 按 commit 重新 `anchor build` → `sha256sum target/deploy/flp_treasury.so` 应一致（可复现构建）。
4. 对照本文第二节的常量表与源码，确认数字一致。
5. 逐条对照第三节的 19 条核心指令 + 第五节的可变面，确认没有第 27 条以外的入口（`grep -c "    pub fn "` 应为 27）。

---

## 七、后续功能（股票代币化、预测市场）的边界

`flp-treasury` 的职责到此为止：**收税 → 拆桶 → 分红 → 买入销毁 → 加池**。后续新增业务一律**另起独立程序**，通过 CPI 与 FAIR / 金库交互，不修改本程序、不升级本程序：

- 新增程序有各自的 `PROGRAM_ID` 与各自的升级策略（可升级或同样烧权）
- 本程序的规则与地址不变，已上线的 FAIR 与金库不受影响
- 前端通过 `lib/networks.ts` 切换 / 增加 program id，属于配置层，不触碰链上规则

---

## 八、构建指纹（供发布记录引用）

| 项目 | 值 |
|---|---|
| 程序名 | `flp-treasury` |
| Devnet Program ID | `HC1tsAyxoFKbtP1J4zXqHFHyC6QZkLYw4MVPAqp7Nzy4` |
| Devnet 链上字节码 sha256（`solana program dump` 实测） | `dcecf83eb3469bddcf78596eae1f2317de5a79a046c84bc8190ee752f2c65179`（728672 字节） |
| 公开镜像 commit | `c6e3a53` |
| 状态 | Devnet 全流程通过；主网 Program ID / verify 绿标 / 烧权签名待发射后公布 |

> 源码 ↔ 链上字节的可验证构建以**主网冻结 commit** 重跑 solana-verify 为准。本地 `anchor build` 哈希因工具链差异不等于链上哈希，不作为锚点；历史 verify 产物随源码迭代已过期。
