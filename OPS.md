# 上线运维手册（发币 / 迁移 / 费用领取）

本文件保留历史 Devnet 操作记录。**2026-12-01 安全修复后的当前口径以 README.md、IMMUTABILITY.md 和本轮修复验收报告为准**；下文涉及累计加池计数、5 亿上限、sweep、旧初始化参数或旧 Config 偏移的历史命令不得直接照抄执行。

当前加池无累计上限、无 sweep；初始化同时创建 DividendAuth 并锁定唯一子币 DBC 模板。任何交易脚本执行前必须先匹配新 IDL。

> **2026-12-01 三号世界重置（当前 Devnet 锚点）**
> Program `CcCALrx4pQTRBLAjssUXYrDV65qiyU7kZFLyJm7HGkdC`；config `B2odaJdu…`；母币 mint `4ynTn4fR…`；DAMM 池 `54S955EZ…`；DBC 池 `FE7P9kmG…`。
> 源码 commit 公开仓 `90936ce` / 私有仓 `e9fd024`；Docker 可验证构建 hash `2e8464e9…` = 链上 hash ✅；verify PDA `1k1uxK5y…`（isVerified=true）。
> 22/22 链上断言通过；25 条指令（非旧 19/27）。
>
> **⚠️ 主网 leftoverReceiver 硬警告**：Devnet 三号母币曲线复用了旧 DBC config `DX6h7GhU6MZDALX34PgoAmPCnZeiqctEPk51Ca243Sjv`，其 `leftoverReceiver` 仍指向**旧程序**的 dev_vault（`F6RKgHnG…`），导致 50M leftover 进了旧 vault 而非新 vault（`8q6gr9xa…`）。Devnet 可接受（vest 腿已在二号世界验过 + anchor tests 覆盖），但**主网必须新建 DBC config 并把 `leftoverReceiver` 设为主网 dev_vault PDA**，否则 leftover 成孤儿、团队 vest 不可领。
>
> **⚠️ 主网 DAMM_MIGRATION_CONFIG**：合约硬编码 `A8gMrEPJkacWkcb3DGwtJwTe16HktSEfvwtuDh2MCtck` 是 devnet 值（index 20006 空壳，protocol_fee=0、activation_type=0），主网构建须换为官方 config（首选 index 72 `5ZgUWM42XD3ioV46N7aBJbuWHbotsw8eM1PFgnvkTtPQ`，见 §3.2）。
>
> **Keeper 交接**：`keeper.env` 的 `PROGRAM_ID` 须改为 `CcCALrx4pQTRBLAjssUXYrDV65qiyU7kZFLyJm7HGkdC`，改后 `sudo systemctl restart flp-keeper`（或对应运维方式）。Keeper 代码已适配 25 条指令 + record_launch + OnlyB。

> **2026-11-27 起最终口径（覆盖下文所有"转账税"条目）**
> 0.5% 已从 Token-2022 **转账税**改为 **交易端费用**（DBC 曲线费 + 迁移后 DAMM 池费，全 SOL 结算）。
> mint 不再带 `TransferFeeConfig`；`settle_token_tax` / `harvest` / `split_fees` 三条指令已删除。
> 下文第 1 节、第 4 节中关于 `withdrawWithheldAuthority`、`transferFeeBasisPoints`、三桶 ATA 的步骤**全部作废**，以本节与第 4.5 节为准。

## 0. 部署前检查（缺一条就停手）

- [ ] `flp_treasury.so` 用原 `flp_treasury-keypair.json` 部署，`solana program show --url <集群>` 的 Program ID 与 PDA 派生一致：
      `config = PDA([b"config"])`、`token_config = PDA([b"token_cfg", mint])`、`stats`、`dividend_vault`、`ops_vault`、`liq_vault`、`sol_buffer`、`buyback_buffer` 全部用同一个 Program ID 派生。新账本重新部署会让地址全变，对外公布过的地址必须重新核对。
- [ ] 构建复现、Solscan 源码验证、初始化账户核验和恶意输入回归全部完成后，再由发布负责人决定是否 `set-upgrade-authority --final`；不得在未验收的发射交易中提前烧掉修复能力。
- [ ] 权限清单以当前 25 条指令和 IMMUTABILITY.md 为准：除三个一次性 pool/curve setter 外，还存在两个阈值、税权路由、运营/keeper 地址与分红签名权轮换，不得再宣称“只有三个 setter”。
- [ ] IDL 指令数应为 **25**：`grep -c '"name"' target/idl/flp_treasury.json` 仅作参考，以 `node -e` 统计 `idl.instructions.length === 25` 为准。

## 0.1 升级权移交（T12）：主网部署后第一步，不完成就等于费权归零

> 程序能签 claim、admin 拿不走费 —— 这些都建立在"没人能换程序"之上。
> 只要 upgrade authority 还在热钱包，换一份程序就等于把 claim 的签名权和所有费率一起改写。
> 所以部署完成后的**第一步**不是发币，是移交升级权。

1. **移交 upgrade authority 到 Ledger**
   ```bash
   solana program set-upgrade-authority <PROGRAM_ID> \
     --new-upgrade-authority <LEDGER_PUBKEY> \
     --keypair <deployer-keypair.json> \
     --url <mainnet-rpc>
   ```
   Ledger 上确认时核对：程序地址、当前 authority（deployer）、新 authority（Ledger key=0）。签名一笔，不可回滚。
2. **验证 authority 已变**
   ```bash
   solana program show <PROGRAM_ID> --url <mainnet-rpc>
   # 期望：Authority: <LEDGER_PUBKEY>（不再是 deployer 热钱包）
   ```
   两个字段都要核：`Authority` 与 `Last Deployed Slot`（确认没有并发部署）。
3. 通过后把 Ledger 公钥写进发布记录，并且**不再用 deployer 热钱包签任何程序指令**（含 `solana program deploy --final`）。
4. 若后续决定彻底弃权（`--final`），那是另一笔不可逆操作，必须在"迁移后 claim 全绿"之后再考虑。

## 0.5 本轮定稿的数字（写死，不用再算）

| 项 | 值 | 备注 |
|---|---|---|
| 母币总量 | 1,000,000,000 | DBC `createPool` 一笔内建成并铸满，`mintAuthority = null`、`freezeAuthority = null`（实测） |
| 进 `dev_vault` | 50,000,000（0.5 亿） | 480 天释放：180 天 cliff + 10×30 天 |
| 曲线卖 | 700,000,000（7 亿） | `percentageSupplyOnMigration = 25`，余量即曲线侧 |
| 迁移阈值 | 394.0 SOL（`394_000_000_000` lamports） | 不是 394.0619：实测曲线到 394,061,899,999 就差 1 lamport 迁不走（`6033 InsufficientLiquidity`），必须留余量 |
| 进池 | 250,000,000（2.5 亿） | 不是 3 亿 |
| 平台其它币 | 总量 1e9，曲线/进池 7/3 | 无 dev 预留 |
| 费率 | 0.5%（100 bps） | `creatorTradingFeePercentage = 100`，无动态费 |
| 拆分 | 母币 40/30/20/10；子币 85/10/5 | 全部 SOL |

## 1. 发币前（一次性准备）〔作废·转账税时期，仅保留 mint keypair 落盘要求〕

- [ ] **mint keypair 落盘，且必须是"链上尚不存在"的新 keypair**。DBC 的 `createPool` 会自己 `createAccount + InitializeMint + 铸满 + 弃权`，预建会报 `Allocate: account ... already in use`。写入 `keys/<run>.json`（含 mint keypair、DBC config keypair）。
- [ ] **`feeClaimer` 必须是 `token_config` PDA**：`PDA([b"token_cfg", mint], PROGRAM_ID)`。DBC 的 partner 侧费与 creator 侧费都归它，之后由 `claim_token_curve_fee` 自签领取。
      全局 `config` PDA（`[b"config"]`）只用于母币那条曲线，两者不可混用。
- [ ] `creator` 在 `createPool` 时是签名者，**建池后立刻 `transferPoolCreator` 到 `token_config` PDA**（`launch.ts` 已内置这一笔；失败会抛错，不静默）。
- [ ] 迁移参数：`migrationOption = MET_DAMM_V2`、`migrationFeeOption = Customizable`（`feePercentage = 0` / `creatorFeePercentage = 0`）、`lockedVesting` 全 0、`creatorPermanentLockedLiquidityPercentage = 100`（2.5 亿 LP 永久锁定，防抽池）。
- [ ] `dammConfig` 必须是**已存在的 DAMM v2 config 账户**。本地链没有（`createConfig` 是 DAMM operator 权限），主网用官方 config；迁移前先 `fetchConfigState` 确认它存在，否则迁移会在第一个账户校验就失败。


## 2. 建池与推价

- [ ] 建池 + 首买：首买金额进池后 `quoteReserve` 应为 `买入额 × 0.995`（0.5% 转账税在收款侧扣）。
- [ ] 曲线容量等于迁移阈值（生产常态，差值为 0 lamports）→ **收尾必须循环 `PartialFill`**，`amountIn = 剩余阈值 + 5 SOL`，直到 `migrationProgress >= 2`；单笔 `ExactIn` 永远报 `6033 InsufficientLiquidity`，不要重试。
- [ ] 每次补单后核对 `quoteReserve`，到位后 progress 必须为 2 才可迁移。

## 3. 迁移 DAMM v2

- [ ] 迁移前再查一次 pool authority PDA 余额 ≥0.2 SOL（`stageMigrate` 内已做硬前置，人工不要绕过）。
- [ ] 用 SDK 原生 `migrateToDammV2({ payer, pool, dammConfig })`，先设 `feePayer + recentBlockhash`，再 `tx.sign(admin, nft1, nft2)`，直接 `sendRawTransaction`（否则报 `Signature verification failed` / `recentBlockhash required`）。
- [ ] 迁移后断言：`migrationProgress = 3`、`isMigrated = 1`；DAMM v2 池 owner 为 cp-amm；金库余额 = 注入量的 99.8%（扣 0.2% 协议流动性迁移费）。
- [ ] **把 position NFT keypair 落盘**，不要只留在内存。

### 3.1 迁移触发条件的实测结论（2026-11-27，v6 / v6d 本地链）

- **曲线永远卖不到阈值**：`migrationQuoteThreshold` 是买入上限，任何取值下 `quoteReserve` 都停在 `threshold - 1` lamport（394.0 → 393,999,999,999；393.0 → 392,999,999,999），`isMigrated` 恒为 0；此刻再买任意金额报 `6033 InsufficientLiquidity`（`virtual_pool.rs:596`）。所以「曲线卖光前自动触发迁移」不成立，394.0 与 394.0619 在这一点上表现完全一致。
- **迁移指令本身不看阈值**：在封顶状态直接调 `migrateToDammV2` 能进 `Instruction: MigrationDammV2` 并 CPI 到 DAMM v2 —— 迁移不靠最后一笔 swap，那个「差 1 lamport 迁不走」不成立。
- **封顶时刻的剩余 base 正是要迁移的量**：394.0 封顶时 `baseReserve ≈ 300,000,000` 枚（= 2.5 亿进池 + 0.5 亿 leftover + 舍入），与「卖光」路径结果等价，因此阈值仍取 **394.0**，叙事不必再改。
- **本地 fork 主网 DAMM config 的边界**：自构造的 328 字节 Config 账户（owner `cpamdp…`、discriminator 与主网一致）已能通过 `AccountOwnedByWrongProgram` 与长度校验，但被 DBC 自己的 `InvalidConfigAccount (6024)`（`migrate_damm_v2_initialize_pool.rs:637`）拦下 —— DBC 会校验 DAMM config 的若干字段（`collect_fee_mode=2`、`activation_type=1`、`config_type=0`、`protocol_fee_percent=20`、`index=0`、`permission=0` 这组值未通过），而真实字段值只能从主网官方 config 读。**主网上 dammConfig 用官方地址时该校验天然满足，此项是本地伪造数据的局限，不是上线风险。**
- **主网前必查（2026-11-27 定案：本地停手，不再盲试字段）**：Devnet RPC 恢复后（或换稳定 Devnet 端点，不再依赖原先那条 ETIMEDOUT 链路），用**官方 Devnet DAMM config** 跑完整链路 —— 建池 → 买满封顶 → 手动 `migrateToDammV2` → 断言 DAMM position owner = FAIR config PDA → `claim_pool_fee` 由 config PDA `invoke_signed` 成功（全程无 admin 签名路径）。**Devnet 绿了才算闭环**。主网部署时以链上读到的官方 `dammConfig` 字段（尤其 `protocolFeePercent`）为准，不硬编码任何假设；`A8gMr…` 仅作候选记录。

### 3.2 主网 DAMM config 实测读数（2026-11-27，Helius 主网 RPC 解码）

- 枚举 `deriveConfigAddress(index)` 的 index 0~79：**80 个全部存在、全部 `protocol_fee_percent = 20`**。`referral_fee_percent = 20` 亦普遍存在，但 referral 只在池里设置了 referrer 时才生效；我们迁移不设 referrer，**不影响净收 40 bps**。
- **首选 dammConfig = index 72 `5ZgUWM42XD3ioV46N7aBJbuWHbotsw8eM1PFgnvkTtPQ`**（备选 index 73 `H2kJk19CB2UMkwkaSfirvsspUD83baF36F2XJpqVueTd`、index 79 `4SsEt3ua3QaAJDz4ByL9XdELoYfqr5RVCsaK7Nzgcb8A`）。这一批是 `collect_fee_mode = 2 (Compounding)`、`activation_type = 1 (Timestamp)`、`config_type = 0`、`permission = 0`、`pool_creator_authority = 1111…`，与我们的 `migratedCollectFeeMode = Compounding` / `activationType = Timestamp` 完全匹配。
- `A8gMrEPJkacWkcb3DGwtJwTe16HktSEfvwtuDh2MCtck`（index 20006）实测为 `protocol_fee_percent = 0`、`referral = 0`、`collect_fee_mode = 0`、`activation_type = 0 (Slot)`、`config_type = 1`、base fee 全零 —— **特例空壳，不得作为默认**；`activation_type = 0` 与我们的 Timestamp 配置冲突，拿它迁移会失败。
- partner 系列 index 20000~20005 为 `collect_fee_mode = 1`、`proto = 20`、`permission = 1`、`creatorAuth = FhVo3…`；若日后改走 OnlyB 模式，可用这一批。
- **Devnet 迁移必须断言的 claimable 公式**：`claimable = 总费 × 80% × (1 − compounding_fee_bps / 10000)`。我们 `compounding_fee_bps = 0`，所以 claimable 应等于 `总费 × 80%`（逐 lamport 对齐）；必须排除「费用被自动留在池储备里导致 claim 变少」这一情形，否则说明 Compounding 路径的领取方式与预期不符。
- 配置提醒：`.env` 的 `DEVNET_RPC` 曾被填成主网 Helius 端点，跑 Devnet 前必须先改，否则会真的打到主网建池花钱。


## 4. 税务结算〔作废·转账税时期〕

> 已删除 `settle_token_tax` / `harvest` / `split_fees`。本节仅作历史记录保留；现行流程见 4.5。

- [ ] 首次跑 `initialize_config`（幂等，若 config PDA 已存在则跳过）→ `init_token_config(tax_dest, fee_bps, max_fee)`。
- [ ] 三个税桶（fee / buyback / liquidity）owner 都是同一个 `token_config`，**ATA 派生会撞成同一地址**，必须建三个独立 token account。
- [ ] 带 `TransferFeeConfig` 扩展的 mint，token account 空间按 `getAccountLenForMint` 开（**182 字节**，不是 165），否则 `InitializeAccount` 报 `InvalidAccountData`。
- [ ] `settle_token_tax` 的 `remaining_accounts` = 所有 withheld > 0 且 ≠ fee_ata 的账户（含交易池金库、creator ATA、两个税桶）。漏掉的账户下轮再扫。
- [ ] 断言三层（`_verifyTax.mjs` 自动出 PASS/FAIL）：
      1. 源 withheld 汇总减少 = 本轮抽入中转；
      2. fee_ata 结算后余额 = 0；
      3. 三腿到账 = 抽入的 85% / 10% / 5%（内部转账不再扣费）。
- [ ] 预期行为：每轮只回收源账户 withheld 的 **99.5%**，0.5% 因 Token-2022 费率按 epoch 生效而留在源账户、下轮滚入（几何衰减 8,088,300 → 40,441 → 202 → 1）。这是提现通道属性，不改分配比例。

## 4.5 费用领取与分账（现行，2026-11-27 v6 账本实测）

**三条 permissionless 指令，签名方都只能是程序自己的 PDA：**

| 指令 | 谁签 | 领什么 | 结果 |
|---|---|---|---|
| `claim_curve_fee` | `config` PDA（母币曲线 creator 已 `transferPoolCreator` 到它） | 母币 DBC 曲线的 creator 费 | WSOL close 进 `sol_buffer` |
| `claim_pool_fee` | `config` PDA | 母币 DAMM v2 池的 position 费 | 进 `sol_buffer` |
| `claim_token_curve_fee` | `token_config` PDA | 某新币曲线的 creator 费 | 当场按 85/10/5 落地 |

- [ ] **母币分账**：`claim_curve_fee` 之后再跑 `split_sol_fees`，按 40/30/20/10 拆进 `buyback_buffer` / `dividend_vault` / `liq_vault` / `ops_vault`。指令会先把四个桶补到 `RENT_MIN_LAMPORTS` 再按比例分，**不要手动预充**。
- [ ] **子币分账**：`claim_token_curve_fee` 一步到位，不需要额外拆分。`tax_dest = 1` 时 85% 自动进 FAIR 加池金库而不是 creator 钱包。
- [ ] **每次领取都会创建/关闭一个 WSOL ATA**，租金 2,039,280 lamports 往返；合约已把这部分从"费用收入"里剔除，对账时不要把 `sol_buffer` 的毛增量当收入。
- [ ] **费率实际值**：DBC 总费 100 bps 中，20% 归 Meteora protocol，剩 80% 归 creator。因为 `creatorTradingFeePercentage = 100`，partner 份为 0，**协议净拿 0.4%**（对外口径仍是"交易 0.5%"）。若要净拿 0.5%，必须把 `baseFeeBps` 提到 62.5 —— 这是主网前最后一个待拍板项。
- [ ] **迁移阈值定为 394.0 SOL（`394_000_000_000` lamports）**。v6 实测曲线卖到 `quoteReserve = 394,061,899,999` 就报 `6033 InsufficientLiquidity`，差 1 lamport 永远迁不走；阈值设 394.0 后曲线卖光前就会触发迁移。
- [ ] **迁移后的 LP 归属待主网验**：本地链没有 DAMM v2 config 账户（`createConfig` 需要 DAMM operator 签名），迁移无法在本地完整跑通。迁移后第一件事是查 DAMM position 的 owner 是否可由 `config` PDA 自签 `claim_pool_fee`；若不是，必须补一条 `claim_lp_token` 路径，否则 0.25% 池费与 LP 费权会落在迁移调用者手里。
- [ ] 子币进入 DAMM 阶段后的池费，需要一个 `claim_token_pool_fee`（`token_config` 签、position 由 `token_config` 持有）；本轮只做了曲线阶段的 `claim_token_curve_fee`。

## 5. 事后核对（每次结算后）

- [ ] `sol_buffer` 分成四笔后必须剩 `RENT_MIN_LAMPORTS`；四个桶的增量比例应为 40 / 30 / 20 / 10（v6 实测：7,187,680 → 2,875,072 / 2,156,304 / 1,437,536 / 718,768，逐 lamport 精确）。
- [ ] 子币：`claim_token_curve_fee` 后 creator / `buyback_buffer` / `ops_vault` 增量应为 85 / 10 / 5（v6 实测 8,000,000 → 6,800,000 / 800,000 / 400,000）。
- [ ] 分红：`post_dividend_root` 前确认分红金库 ≥ 20 SOL；根上链后 `claim_dividend` 逐人领取。

## 6. 已知不做的动作

- 不加 `set_*` / 暂停 / 关闭 / 迁移入口；不改税率先行后审。
- 不手搓 Anchor 账户表，一律用 SDK 推导（手搓易漏 cp-amm 的 funding 账户）。

## 7. harvest → split_fees 实测补充（2026-11-26，8902 本机账本）

- **split_fees 不置零费率**：burn 腿全额，其余四条转账腿各被扣一次转账税，withheld 落在目标桶上（1% 时期实测：应分 1,500,000 → 实得 1,491,000 + 9,000 withheld；0.5% 口径 → 1,492,500 + 7,500）。
  - keeper 的 harvest 源账户名单**必须包含 5 个税桶**，否则 split 产生的 0.5% 永久卡在桶上。
  - 实测二次 harvest 已全额回收（9,000 → tax 桶），断言 PASS。对外口径不变：85/10/5 长期汇总 100%，转账税每跳滚存。
  - 对账用三元比对：应分 = 实得 + withheld，不能只看实得。
- **Anchor IDL 参数名是 snake_case**：camelCase 键被静默忽略，pubkey 会落成全零（曾把 config.fair_mint 写成 1111…1111，harvest 报 ConstraintTokenMint 2014）。所有 coder.instruction.encode 一律 snake_case，且发交易前回验编码含目标 pubkey 字节；config PDA 无法重初始化，出错只能换账本重建。
- **本机 validator 确认超时**：sendTransaction 的 30s 内置确认经常超时但交易已 finalized；脚本统一改为轮询 getSignatureStatus。mintTo / createAssociatedTokenAccount* 等 spl-token helper 自带 sendAndConfirmTransaction，必须改走 createMintToInstruction 自建交易。

## 8. 迁移链路单 mint 端到端（2026-11-26，8912 账本）

- 覆盖：带税 DBC 曲线 → 首买 → PartialFill 到 progress=2 → 迁移 DAMM v2 → harvest → split_fees，六组断言全 PASS（脚本 `flp-curve-lab/_runFairE2E.mjs`）。
- **建池后必查两条**（写在 stageConfig / stagePool 里，失败即停）：
  1. 解 config 账户，`fair_mint` 非零且 == 目标 mint、`cp_amm_program` 正确、`fair_pool` == 派生池；IDL 参数名写 camelCase 会被静默忽略成零值 pubkey，只有这条能早发现。
  2. 解 mint 的 transferFeeConfig，`withdrawWithheldAuthority` 必须 == 全局 config PDA；DBC 的 `feeClaimer` 决定它，填错 harvest 的 `invoke_signed` 签不过。
- **split_fees / settle_token_tax 的乘法必须是 u128 中间量**：`balance * BPS / 10_000` 用 u64 时，余额超过约 461 万枚（split）或 1,840 万枚（settle，9 位小数）直接 panic `attempt to multiply with overflow`。小额测试碰不到，真实税池一进来就炸。上线部署的 .so 必须是 u128 版。
- harvest 的源账户必须同时包含：交易池金库/池内 token account、admin/buyer ATA、**以及 5 个税桶**（split 会把 0.5% 留在四个目的地桶上）。实测第二轮 harvest 回收 48,529.8 枚，税桶从 0 回到 48,529.8。
- split 的四腿实得是 99.5%（burn 腿除外），对账口径：应分 = 实得 + 残留 withheld；抹零误差全部落在 ops（`ops = balance - 40% - 30% - 20%`）。
- 迁移前置仍为 pool authority PDA 预充 ≥0.2 SOL（本轮实测 0 → 0.2 后迁移成功）。

## 9. 资金出口验证：auto_add_liquidity / burn_fair_from_buyback / 池买卖（2026-11-26）

**9.1 `initialize_config` 的 `fair_pool` 必须预派生为迁移后的 DAMM v2 池**
- `fair_pool` 是不可变字段。若填 DBC 派生池（迁移后作废），则 `burn_fair_from_buyback` 与 `claim_pool_fee` 里 `address = config.fair_pool` 的约束**永远撞车**，指令彻底不可用，只能换 program/config 重建。
- 正确姿势：建池前先 `derivePoolAddress(A8gMrEPJ…, FAIR, WSOL)` 算出 DAMM v2 池地址（`A8gMrEPJ` 是官方 Customizable config，迁移必然落到它），把它写进 config。
- 已实测验证：val17 账本用预派生地址初始化 → 曲线 → 880 SOL → 迁移，落地的池地址与预派生值逐字节一致 → burn 一次通过。
- 另：`buyback_buffer` 只有 PDA（seed `buyback_buffer`），**没有任何 init 指令**，只能由 keeper 直接给它转 lamport 来“开户”；余额需 ≥ `amount + 租金`，且 amount ≥ `RENT_MIN_LAMPORTS`(890,880)。

**9.2 burn_fair_from_buyback 实测守恒（4 轮，0.05–0.1 SOL）**
- `supply` 减少量 == `config.total_burned` 增量 == 本轮 `fair_ata` 全额烧掉量，逐位相等（4 轮全 PASS）。
- 输入 SOL 全额进池：SOL 金库 `+amount`（精确到 lamport）；FAIR 金库毛额减少 = 销毁量 + 本轮 0.5% 扣税（税落在**接收方** `fair_ata` 的 withheld，可被 harvest 回收）。
- `fair_ata` 烧后回到原额（不吃历史残留）；`wsol_ata` 收尾被 close。
- 租金账：`buyback_buffer` 净减 = `amount − 2,039,280`（wsol ATA 若已存在，其租金 close 时退回 buffer；若由指令自建则租金不退）。对账时不要把它当成“多扣了 0.002 SOL”。
- **没有第 7 处 u64 溢出**：该指令只有 `total_burned.checked_add(bought)`，无乘法；金额换算全在 cp-amm 内部。溢出高危区仍是 split_fees / settle_token_tax 两处（已改 u128）。

**9.3 auto_add_liquidity 补充结论**
- 0.5% 税“加在毛额上”：liq_pair 桶减少量 = 池 A 金库净增 + 金库 withheld；`config.fair_added_to_pools` 计的是毛额。
- 池 A 金库净增与计划值可能差 1 个基础单位（cp-amm 抹零），断言容差取 ±2。
- LP position NFT 归 config PDA，`permanentLockedLiquidity > 0`；position 的 token program 必须传 Token-2022，传 classic 报 `InvalidProgramId 3008`。

**9.4 迁移后 DAMM 池买卖（cp-amm SDK，0.05 SOL 往返）**
- 走 `@meteora-ag/cp-amm-sdk` 的 `amm.swap`：**input=WSOL 时 SDK 会自己从 payer 原生 SOL 里 wrap**，脚本里不要再手动 transfer+sync_native，否则双花必失败；output=WSOL 时 SDK 自动 unwrap 并 close WSOL 账户，余额要看原生 lamport 差，不是 token 余额。
- 1% 时期实测：买 0.05 SOL → 净收 10,267 枚（毛 10,371，1% withheld 落 admin ATA；0.5% 口径下同额买入净得约高 0.5%）；卖回同量 → 池 FAIR 金库 withheld +102.67（**卖出方向的转账税落在池金库上**，本合约没有针对池金库的 withdraw 入口，需把池 FAIR 金库加进 harvest 源，否则这部分永久沉淀）。往返损耗 2.49% = 1%×2 + 池费 + 冲击。
- 价格冲击与预期一致（0.0115%），SOL 金库精确 +amount，FAIR 金库精确 −net。

**9.5 上线前三条“顺序不可逆”**
1. `fair_pool` 必须是 DAMM v2 池预派生地址（写错只能换 program）。
2. `withdrawWithheldAuthority` 必须 == 全局 config PDA（DBC `feeClaimer` 决定，写错 harvest 签不过）。
3. 部署的 `.so` 必须是 u128 版（split/settle 乘法）。



## 10. 分红链路：post_dividend_root -> claim_dividend + merkle 快照（2026-11-26，val18 全绿）

**10.1 快照与树（与合约逐位一致）**
- `leaf = keccak(round_le8 || claimant || amount_le8)`；`hash_pair(a,b) = keccak(min||max)`（先按字节序排序，交换律安全）；`node = leaf`，逐项 `hash_pair(node, proof_i)` 累加后必须 == root.
- Node 侧 keccak 用 `@noble/hashes/sha3` 的 `keccak_256`，与链上 `keccak::hashv` 同结果。
- 快照持仓必须用**带税转账后的实收余额**（`transfer_checked` 收 99.5%），否则分配比例与链上余额不符。

**10.2 claim_dividend 语义（与两条常见误设断言不同）**
- 它是 `dividend_vault → claimant` 的**纯 lamport 划转**，无代币、无转账税、不建不关 WSOL 账户。
- 正确对账式：`金库减少 == amount`；`claimant 净增 == amount − claim_record 租金 − fee`（claim_record 租金实测 1,280,640 lamports/人，payer = claimant）。
- 重复领取被 `init` 的 `claim_record` 挡住（Anchor `AccountAlreadyInUse` → `custom program error: 0x0`）。

**10.3 上 root 的前置**
- `post_dividend_root` 要求 `amount > 0`、`dividend_vault.lamports >= amount`、**且 `dividend_vault.lamports >= DIVIDEND_THRESHOLD_LAMPORTS`（20 SOL）**。
- 因此桶里的 FAIR 必须先经 `swap_bucket_to_sol(0)` 换成 SOL；若桶不够 20 SOL，先从 admin 补 FAIR 再卖（实测 21.88M 枚 → 23.77 SOL）。
- `round_state` 的 seeds 用 `config.dividend_round` 的**当前值**，成功后 `dividend_round += 1`。

**10.4 `swap_bucket_to_sol` 的 WSOL ATA payer（已修，2026-11-26）**
1. **原 bug**：`create_idempotent` 的 payer 写成 `config`（171 字节带 data 的账户），system transfer 报 `Transfer: from must not carry data`；而该指令结尾又 `close_account` 掉 WSOL ATA，所以第 2 次起必然失败（首次只是因为 keeper 预建了 ATA 才没暴露）。
2. **修复**：`SwapBucketToSol` 末尾新增 `payer: Signer<'info>`（第 19 个账户，`mut`），`create_idempotent` 的 payer 从 `config` 换成它；`authority` 仍是 `config`（签名逻辑不变），业务逻辑、阈值、比例一律未动。IDL 已重建，`.so` 已升级部署（val18 / 8932，部署 tx `59tfYAH8…`，ProgramData 长度 543,296 → 553,536，Last Deployed slot 7,471）。
3. **升级后实测（`_runPayerFix.mjs`，全部不预建 ATA）**：
   - 首次：卖 7,999,200 枚 → 金库 +8.796651672 SOL；`config` lamport 变化 **0**；keeper 减少 0.00204428 = fee 5,000 + ATA 租金 2,039,280；桶减少 == 卖出量；转账税 withheld +79,992（1% 时期实测）。
   - 二次：卖 7,920,000 枚 → +8.298436547 SOL；同样 `config` 零变化、keeper 只扣 fee + 租金、ATA 执行后被 close。
   - 分红链路未受影响：`post_dividend_root` 上 root 与本地一致、`dividend_round` 1 → 2、两人 claim 金额守恒（`_runPayerFix.mjs` 同时复跑）。
4. **调用点注意**：账户顺序在原 18 个之后追加 `payer`（signer + writable，放宽的普通钱包即可），keeper 只需保证自己账上有约 0.00204 SOL 付 ATA 租金（close 时这笔租金随余额一起退回 dividend_vault）。`config` 无需再留 SOL 付租金，但仍建议保留少量（见 10.3 的 rent 与账户创建路径）。


**10.5 领取后立刻 swap**
- 领取给的是**原生 SOL**，cp-amm SDK `amm.swap` 会自动 wrap 输入，脚本不插手 → 无双花。实测 h1 领 10 SOL 后立刻买 0.05 SOL：池 SOL 金库 +0.05 精确、钱包减少 0.050005（= 0.05 + fee）。

**10.6 对账口径**
- 未分配的 dividend_vault 余额滚入下一轮，不单独结算；`config.total_dividends` 只记已领部分。
- 本轮实测：桶 21.88M 枚 → 23.77 SOL；发 20 SOL；三人领完；金库余 6.453612154 SOL。

**10.7 `claim_pool_fee` 的出口（2026-11-26，val18；原"不可验"结论已由 10.7.1 关闭）**

出口（代码级，`lib.rs` 431–484）：SOL 侧由 `close_account` 直接进 `sol_buffer`（**不是 dividend_vault**），FAIR 侧进 `pair_ata`（即 liq_pair 桶）。两侧都不进 `split_fees`，不按 40/30/20/10 再分——池费是"加池燃料"，不是"税收"。

前置盘点（val18 / FAIR 池 `9pzJkvfA…`）：
1. `config.fair_pool == 9pzJkvfA…` ✓（读的是 DAMM 池，不是 DBC 派生池）。
2. 池内唯一 position `D4dY1Z8SV…`（NFT `C422vJ1K…`）：`permanentLockedLiquidity` = 全池 liquidity，`unlockedLiquidity = 0`、`vestedLiquidity = 0` → 100% 永久锁定成立。
3. **（历史，已由 10.7.1 解决）当时该 NFT 的持有者是 admin，不是 config**。合约 `claim_pool_fee` 固定传 `owner = config` 并只用 config PDA 签名，DAMM 校验 `position.owner == owner` → 必被拒。
4. `config.fair_added_to_pools = 0`，说明从未走过 `auto_add_liquidity`；账本上的 config position 来自迁移锁仓 LP 的 NFT 转移，不是 `auto_add_liquidity` 新建。

**10.7.1 已实测通过（方案 B：position NFT 转给 config PDA，2026-11-26）**

做法：把迁移锁仓 LP 的 position NFT `C422vJ1K…` 从 admin 的 token account `CnzuaRFf…`（165 字节，非 ATA，DAMM 手工建的）转到 `ATA(NFT, config)` `Ft72rnpz…`（170 字节），再调合约 `claim_pool_fee`。config 是 PDA，无签名能力 → **NFT 转进去即永久归协议，不可转出**，"LP 永久锁定且归协议"从文案变成链上事实。

交易与结果（val18，RPC 8932）：

| 项 | 值 |
|---|---|
| NFT 转移 tx | `4cnoTHzxwqgEAcR5JdrTp29FMfrzHC6QJ3oT3SBLkmzggiTwHRvwMyoCTm3vdp2ArKrhNwBhJdjoUgy3ZkuC2EhC` |
| 转移后 holder | `EBjSYBgJzbig4E7DmbDJExgCTyJ6ZiumnhBQkcWAZWGS`（config）✓ |
| claim tx | `5bPfRG2u1R5NRjieyKABp8VbqX86zoRHBwKxVixfEwNt33dn8UdJUJ4JiV41DYY8B5vcdgZjujFEK7a3AhicTcWf` |
| `sol_buffer` 变化 | 5.973864671 → 6.075269214（**+0.101404543 SOL**） |
| `dividend_vault` 变化 | 0（池费不进分红，与代码一致） |
| `pair_ata` / liq_pair 桶 | +0（本池 `feeAPerLiquidity` 全程为 0，FAIR 侧无费可领） |
| position `feeBPending` | 0（已刷清） |

断言全部成立：出口 = `sol_buffer`，不走 40/30/20/10，不进 `dividend_vault`。池费收益方从 **admin 私人** 变为 **协议**，此前 10.7 的审计待澄清项就此关闭。

**10.7.2 实测暴露的两个缺口（下次改合约要带上）**

1. **`claim_pool_fee` 末尾 `close_account(wsol_ata, dest = sol_buffer)` 让该指令只能调一次**。调用后 `ATA(WSOL, config)` 被关闭，二次调用时 DAMM 校验 `token_b_account` 直接报 `3012 AccountNotInitialized`（日志：`AnchorError caused by account: token_b_account`）。主网每次 claim 前都必须先重建 `ATA(WSOL, config)`，否则 keeper/运营的第二轮必炸。
2. **重建 ATA 的租金是 admin 的钱、归协议**。实测重建后再 claim：`sol_buffer +0.00203928`（正好是 ATA 租金）、liq_pair Δ=0、admin 只损手续费 `-0.000005` SOL。也就是说每轮 claim 会净搬 0.00203928 SOL 从 admin 到 `sol_buffer`——**这笔不是池费，是对账时必须剔除的租金搬运**，否则会把租金记成收入。

建议改法（未实施，待代码方定）：`claim_pool_fee` 内部改成 idempotent 建 ATA + 末尾只 close 有余额的 WSOL 或干脆不 close、由运营回收；或给 `ClaimPoolFee` 加 `wsol_ata_payer` 让租金可退给发起人。

**10.7.3 池费与 Token-2022 税是两条独立链路**

- Token-2022 税：`withheld` 记在收款方账户 → keeper 全量扫 → `harvest` → `split_fees`（40/30/20/10）。
- DAMM 池费：累积在 cp-amm position 内部 → 必须显式 `claim_pool_fee` → SOL 进 `sol_buffer`、FAIR 进 `pair_ata`，**不经过 harvest、不 split**。
- 二者不可互替：keeper 收不走 position 里的费，`claim_pool_fee` 也收不走账户 withheld。

**10.7.4 `buyback_buffer` 实测：kind=0 与 burn 都通，真正的缺口是记账（2026-11-26 修正此前判断）**

此前只读账户状态就判定"`buyback_buffer` 不存在 → `kind=0` 必然炸"，实测推翻了这个结论。写入实测：

| 步骤 | 结果 |
|---|---|
| 起始 | `buyback_buffer DPp3A6yh…` 余额 0、账户不存在 |
| 1. 桶里灌 100,000 FAIR → `sell_token_bucket_to_sol(kind = 0)` | **成功**，tx `4QWYxPzW…zBt6`；buffer 从 0 → **0.099803722 SOL**，`tokenConfig.buyback_sol` 0 → 99,803,722 |
| 2. `burn_fair_from_buyback(89,823,349 lamports)` | **成功**，tx `3U41ezxCR2p6j1qoi4n3MJKgtMCTkvsUk2XozvM7dzxmbsG4VNmoA8hmhtebQmPH8HpPZnFuG57HeqXUnwFHxAsU`；FAIR supply −88,705,480,428,087 raw（≈88,705 FAIR），buffer −0.0878 SOL |

机制事实：`sell_token_bucket_to_sol(kind = 0)` 走 `close_account(wsol_ata, dest = buyback_buffer)`，向一个尚不存在的系统账户转 lamports 是合法转账，账户被顺带创建 —— **首笔就把 buffer 建好了，不需要单独的 `init_buyback_buffer`**。20% 抽成的两段（SOL 入 buffer → 换 FAIR 并烧）在 val18 已完整跑通。

**真正的问题：`buyback_sol` 只增不减。** `burn_fair_from_buyback` 只累加 `config.total_burned`（lib.rs 1045–1049），从不扣减 `tokenConfig.buyback_sol`。实测 burn 后 buffer 实际余额 12,019,653 lamports，而 `buyback_sol` 仍是 99,803,722 —— **记账与实际余额永久背离，任何拿 `buyback_sol` 做口径的展示/对账都会高估待烧金额**。修法一行：

```rust
ctx.accounts.token_config.buyback_sol = ctx.accounts.token_config.buyback_sol.saturating_sub(amount_lamports);
```

顺带：`burn_fair_from_buyback` 末尾同样把被关闭的 WSOL ATA 租金（2,039,280 lamports）送进 `buyback_buffer`，与 `claim_pool_fee` 的租金搬运同源 —— 对账时要把"租金"与"抽成"分开。实测：buffer 减少 89,823,349，但最终余额只减少 87,784,069，差额 2,039,280 就是这台 ATA 的租金回收。


## 8. 2026-11-28 定稿：税口径 / leftover / 大额池实测

**程序指纹**：`flp_treasury.so` 550,176 B，sha256 `82d2e0163b0a2136bf314f3cd32fe320dc28165b8b3b7e0c49d46471c1818157`（替换旧的 `f0449bd2…`）。

### 8.1 税只在 SOL 侧结算
- `split_sol_fees` 从 `sol_buffer` 纯 SOL 拆分到 buyback / dividend / liq / ops，比例 `BPS_BURN 4000 / BPS_DIVIDEND 3000 / BPS_LIQUIDITY 2000 / BPS_OPS 1000`。
- 全仓已无 TransferFeeConfig 路径；本轮删除 `swap_bucket_to_sol` 指令与 `SwapBucketToSol` 账户结构（170 行）、死常量 `BPS_TO_BURN / BPS_TO_LIQ / BPS_OPS`、废错误码 `BadBucket / BadMinOut`，`HarvestFailed` 文案改为 "Harvest failed"。
- 注流动性：`auto_add_liquidity` 直接用 `sol_buffer` 的 SOL wrap 成 WSOL + `pair_ata` 的 FAIR 双边注入，随后 `PermanentLockPosition` 永久锁定；没有任何"把代币卖成 SOL"的动作。

### 8.2 claim_pool_fee 由 config PDA 自签（已跑绿）
- `claimPoolFee` 以 `[b"config"]` seeds `invoke_signed` 调 DAMM `claim_position_fee`，1 SOL 与 50 SOL 两笔均成功；FAIR ATA 2,538.058156 → 114,838.430271。
- 未决：`sol_buffer` 增量恒为 2,039,280（WSOL 账户租金退回），未见净 SOL 手续费入账，需读 position `fee_a_pending / fee_b_pending` 定位。

### 8.3 迁移阈值与 PartialFill（实测）
- 394 SOL 池：14 轮买单，最后一轮 `remain <= 10 SOL` 走 `SwapMode.PartialFill`，`quoteReserve = 394,000,000,001`，`progress = 2`，迁移成功。
- 1000 SOL 池（大额压测）：14 轮买单，`quoteReserve = 1,000,000,000,001`，迁移成功，池 `Ai2Bwco3…` size 1112、`protocolFeePercent = 20`、`poolStatus = 0` —— DAMM 池容量与 DBC 阈值无关，几百到几千 SOL 都能正常建池。
- **迁移不自动**：`progress = 2` 只是标记，必须有人签名发 `migration_damm_v2`；keeper 只能在 progress=2 时触发，不能替用户签。

### 8.4 leftover 5%（50,000,000 枚）
- `LEFTOVER=50_000_000` 发币 → 迁移时 `baseReserve = 300,000,001,463,950`（250M 迁移 + 50M 未卖完），DAMM 池实收 `249,500,001,461,019`（扣 0.2% 协议费 500,000 枚）。
- 迁移后 `withdrawLeftover` 成功，`isWithdrawLeftover = 1`；团队地址 ATA 余额 `749,999,998,536,054`（700M 曲线买入 + 50M 预留）。
- 结论：leftover 不会被搬进 DAMM 池、也不会被抛售，只能由 keeper 在迁移后发一笔 `withdraw_leftover` 提到团队地址；与池子流动性无关，不影响价格。

### 8.5 待办
- ~~读 position `fee_a_pending / fee_b_pending`，定位 SOL 侧 40 bps 去向~~ → 已定论，见 8.6。
- 主网 keeper：已实现迁移 + 提预留 + 循环 claim（见 8.7），未主网实跑。

### 8.6 SOL 侧手续费：已打通（2026-11-28 定论）

**根因**
`position_nft_account` 不是标准 ATA。DAMM 迁移建 position 时，NFT（mint `4XDvpTmF…`，Token-2022、decimals 0、supply 1）落在 **`fYLpMUpCD6GVQD66ovwM758qYAAWKv93V2pVpMWd6FH`**，owner 是 config PDA。按 `getAssociatedTokenAddressSync(mint, config, true, TOKEN_PROGRAM_ID)` 派生出来的地址链上不存在 → `AccountNotInitialized (3012)`。
第二个坑：用标准 Token Program 扫 NFT 持有者会返回 0 条（NFT 是 Token-2022），会误判成"NFT 没 mint"。必须用 `TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb` 扫。

**实测（1000 SOL 池 `Ai2Bwco3…`，position `NaBPNZV…`）**
- SDK `getUnClaimLpFee`：未领 = A 侧 `999,799,559` base units（999.799559 FAIR）/ B 侧 `1,599,359` lamports（0.001599359 SOL）。
- `claimPoolFee` tx `4F4toiQssx9HEB7zh7fgPZ1ShFfV5ibWAMVMAxmtHhMo2jttuXVrdqfVoKh4FAKMEsQi5wAeY6f2LTJXHyUAEySE`（模拟 `err=null` 后实跑成功）。
- `sol_buffer` 890,880 → 4,529,519，**delta 3,638,639 = 1,599,359（B 侧费）+ 2,039,280（WSOL 账户租金返还）**，逐 lamport 精确。
- config 的 FAIR pair ATA：0 → 999.799559 FAIR，与 SDK 算出的 A 侧未领额完全一致（证明不是"pending=0 空转一遍 transfer"）。

**费用口径（重要，与文案要做区分）**
- 池子实读 `collectFeeMode = 0`（BothToken），**不是** `OutputToken(1)`；脚本参数 `migratedCollectFeeMode=OutputToken` 与建池结果不一致，建池实际按 BothToken 落地。
- BothToken 下两侧都累积：买入（SOL→FAIR）A 侧累积 FAIR；卖出（FAIR→SOL）两侧同时累积（实测 A 999.8 FAIR + B 0.0016 SOL 并存并同时领到）。
- 所以"40 bps 全在 B 侧"只在 OnlyB 下成立；当前是 A/B 双侧，SOL 侧那份确实在 B（WSOL）。
- **税 0.5% 与池内 0.25% 是两笔东西**：税只在 DBC 曲线阶段、只收 SOL（实测 `creatorQuoteFee 1,583,919,599` + `protocolQuoteFee 395,979,899` lamports，无 FAIR）；迁移后 DAMM 的 0.25% 是 LP 费，80% 归 config position / 20% 归 Meteora，按输出币计价。

**分账边界**
`claim_pool_fee` 只归集不分配：SOL 侧进 `sol_buffer`、FAIR 侧进 `pair_ata`，随后由 `auto_add_liquidity` 双边注池并永久锁仓。4/3/2/1 是 `split_sol_fees` 对税收的分账；85/10/5 是子币税的分账。**LP 费不参与 4/3/2/1**。

**待决策**
- 是否把迁移池改成 OnlyB（只收 SOL 侧），让"税只收 SOL"字面成立，代价是放弃买入方向的 FAIR LP 费；如需改，属合约 + 迁移参数改动。

**复现方式**
1. `node _v6_claim_calc.mjs` 算 position 未领额（A/B）。
2. `node _v6_nft_lookup.mjs` 动态反查 NFT 持有账户。
3. `node _v6_claim_send2.mjs` 发 claim，对比 `sol_buffer` delta。

### 8.7 keeper
- `flp-treasury/keeper/flp-keeper.mjs`（v1.1）：轮询 DBC 池，`progress == 2` 发 `migrateToDammV2` → 迁移后发 `withdrawLeftover` → 之后每 `CLAIM_MS`（默认 5 分钟）发一次 `claimPoolFee`。
- claim 阶段动态处理：扫 cp-amm `Position` 按 pool 反查 position（取 liquidity 最大者）→ 解出 `nftMint` → 在 Token-2022 下反查持有账户（优先 owner = config PDA）→ 传 `position` + 真实 NFT 账户。
- 状态落盘 `.keeper-state/<pool>.json`（`migrated / withdrawn / dammPool / fairMint / claimSigs`），失败指数退避，连续 20 次失败退出。
- 依赖见 `keeper/package.json`（已补 anchor / cp-amm-sdk / spl-token）。`node --check` 通过；**未做主网实跑**（无主网 keeper 私钥）。

### 8.8 迁移池收费模式：OnlyB 已打通（2026-11-28 第二轮实测）

**结论：迁移池的 `collectFeeMode` 由 DBC config 的 `migratedPoolFee.collectFeeMode` 决定，与 DAMM config 无关。**

对照实验（同一套链、同一 config 结构，只改这一个枚举，各跑一次完整发币 → 推阈值 → 迁移）：

| DBC `MigratedCollectFeeMode` | 迁移后 DAMM 池 `collectFeeMode` | 含义 |
|---|---|---|
| `OutputToken` (1)（之前一直用的值） | 0 | BothToken：买卖两侧都累积费 |
| `QuoteToken` (0) | 1 | **OnlyB：只在 SOL 侧累积，A 侧恒为 0** |

补充对照：把注入本地链的 DAMM config（`A8gMrEPJ`）的 `collectFeeMode` 字节从 0 改成 1，再以 DBC=`OutputToken` 迁移，池仍然是 0 —— 证明 DAMM config 不参与这个决定，DBC 迁移自带映射（`OutputToken → BothToken`、`QuoteToken → OnlyB`）。

**OnlyB 池实测（池 `CrexmAy5…`，`collectFeeMode = 1`）**
- 买入 1 SOL（SOL→FAIR）：A 侧 delta = 0，B 侧 +7,449,567,416,305
- 卖出 10,000 FAIR（FAIR→SOL）：A 侧 delta = 0，B 侧 +117,997,423,090
- 合计：**A 侧总 delta = 0，B 侧总 delta 非零**
- tx：买入 `iFoqv9kEEoLg1n3au5rjHuZcBUk6L85eakd1JpPcj8t9Jp5DcuwSwo4L7bcr8TW6LUaNACu9mR5AKFngpqpf8Nh`；卖出 `5CgNyXL33DL2yS2nNGyD2vS2b4P4yscF3yzxDeAMGMKeWMkiGhXyB7o4ZEWghHJHaq6ThTuSTE7mypsYfyPEFat`

**落地改动**
- `flp-curve-lab/_v6_fee_probe.mjs`：`migratedPoolFee.collectFeeMode` 由 `MigratedCollectFeeMode.OutputToken` 改为 `MigratedCollectFeeMode.QuoteToken`。
- 生产建 config 时同样要传 `QuoteToken`，否则迁移池会是 BothToken。

**含义**
- "税只收 SOL" 在迁移后字面成立：买卖两个方向都只在 SOL 侧扣，FAIR 侧不再累积 LP 费。
- `claimPoolFee` 之后只会领到 WSOL 一侧，`pair_ata`（FAIR）不再因 LP 费增长；`auto_add_liquidity` 的 FAIR 侧只来自税收的流动性档，来源更干净。
- 白皮书 2.2 已按此改写，并写明 Meteora 那 20% 由其协议直接收取、不进入 FAIR 分账。


**OnlyB 池 claim 闭环实测（同一池 `CrexmAy5…`）**
- 5 SOL swap 后读 position：`unclaimed A = 0`，`unclaimed B = 24,063,357` lamports。
- `claimPoolFee` tx `5DY4fq1p4uNbpXkkK8MbDfhXDoNoryQdmFtiRgz5uon6FpoHu6f3Bkg61z95HSBJDJY7PQ6ddZQXsDZwLdvfG51e`。
- `sol_buffer` 890,880 → 26,993,517，**delta 26,102,637 = 24,063,357（B 侧费）+ 2,039,280（WSOL 租金返还）**。
- config 的 FAIR pair ATA：0 → 0 —— **OnlyB 下 FAIR 侧一分不进**，与"税只收 SOL"一致。
- position 地址 `2widkHdqD5RTZYaZNEUQeWio6HryqmooAA1ZtjsZdpaZ`；注意新版 Position 没有 `liquidity` 字段，`getUnClaimLpFee` 需手工传 `permanentLockedLiquidity + unlockedLiquidity`。position 的 `pool` 字段不在 offset 8，按 pool 过滤要扫全 program 再 `fetchPositionState` 比对。

**复跑顺序（OnlyB 版）**
`bash _v6_bootstrap_damm.sh` → `LEFTOVER=50000000 MIG_THRESHOLD=394.0 node _v6_fee_probe.mjs` → `node _v6_transfer_creator.mjs` → `MIG_THRESHOLD_LAMPORTS=394000000000 node _v6_migrate.mjs` → `node _v6_fund_mig_accts.mjs` → `DAMM_CONFIG=A8gMrEPJkacWkcb3DGwtJwTe16HktSEfvwtuDh2MCtck node _v6_mig_run.mjs` → `node _v6_pool_mode.mjs` → `node _v6_onlyb_verify.mjs`
