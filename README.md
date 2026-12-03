# flp-treasury

FAIR 母币与平台子币的链上财库、费用分账、分红、回购销毁和永久加池程序。

## 当前经济口径

- 母币与子币总量均为 10 亿枚、6 位小数；发射流程必须撤销 mint / freeze authority。
- 仅母币有 5% dev 预留：180 天 cliff，此后每 30 天释放总量的 10%，第 480 天释放完；子币零预留。
- 曲线费 1.5%，迁移后 0.5%，仅交易侧收 SOL，普通转账无 Token-2022 transfer fee。
- 母币 SOL 费用按销毁 40% / 分红 30% / 加池 20% / 运营 10% 拆分。
- 子币费用按 creator 85% / FAIR 回购销毁 10% / FAIR 加池 5% 拆分。85% 可在发射时选择 creator、公益加池或外接程序自定义数据账户；路由一旦设定不可修改。
- 子币使用唯一官方 DBC 模板。零预留配置为 762.5M 曲线 + 237.5M 迁移，合计 1B。
- 加池无累计 FAIR 上限，没有 sweep。每次加池后 LP 永久锁定。

## 25 条指令

| 指令 | 权限与作用 |
|---|---|
| `initialize_config` | 当前 program upgrade authority；原子创建 Config、Stats、DividendAuth 与各金库，锁定官方子币 DBC 模板 |
| `record_launch` | distributor；读取真实 DBC quote reserve，并以每 mint 一个 LaunchReceipt 防重复登记 |
| `init_stats` | 补建统计 PDA，不修改业务状态 |
| `post_dividend_root` | dividend authority；校验可用余额、outstanding 与门槛，开启一轮 |
| `claim_dividend` | claimant；Merkle proof + 每轮每地址一个 ClaimRecord |
| `claim_pool_fee` | permissionless；领取母币 DAMM 池费，池与接收地址由 Config 固定 |
| `claim_token_pool_fee` | permissionless；领取子币迁移后费用并按固定出口分账 |
| `auto_add_liquidity` | distributor + payer；买入、配对、加池、永久锁定在同一笔交易中完成；链上护栏：单次 ≤20 SOL、1500 slot 冷却、已实现滑点 ≤3% |
| `init_token_config` | creator + payer；登记 mint、creator 和 0/1 二选一税权出口（第三出口由 `set_token_fee_route` 一次性绑定） |
| `set_token_curve` | distributor；验证官方模板、DBC 地址推导、mint 与 pool creator 后一次性绑定 |
| `set_token_pool` | distributor；验证规范 DAMM config、池 PDA、mint 对、OnlyB 与池 creator=DBC 迁移权威后一次性绑定 |
| `bind_token_curve` | permissionless；与 setter 相同链上关系校验，供用户发币流程使用 |
| `bind_token_pool` | permissionless；与 setter 相同 DAMM 校验 |
| `set_fair_curve` | distributor；校验母币 mint、creator、DBC config/pool 后一次性绑定 |
| `claim_curve_fee` | permissionless；领取母币 DBC creator fee，curve 与接收地址固定 |
| `split_sol_fees` | permissionless；母币 SOL 按 40/30/20/10 进入固定金库 |
| `claim_token_curve_fee` | permissionless；子币 DBC 费用按 85/10/5 结算 |
| `burn_fair_from_buyback` | permissionless；以回购金库 SOL 买入 FAIR 并真实 Burn |
| `claim_dev_vested` | permissionless；只能释放给初始化固定的 dev beneficiary，受益 ATA 自动补建 |
| `withdraw_ops` | permissionless；只能把运营金库推给 `ops_dest`，保留租金 |
| `set_liq_topup_threshold` | distributor；调整加池触发门槛，必须大于 0 |
| `set_dividend_threshold` | distributor；调整分红触发门槛，必须大于 0 |
| `set_token_fee_route` | creator；一次性设置外部程序自定义数据账户，不能重设 |
| `set_treasury` | 当前 ops_dest 或 distributor；分别轮换运营接收地址或 keeper 地址 |
| `set_dividend_auth` | 当前 dividend authority；轮换分红签名权 |

## 权限边界

- **keeper / distributor**：可加池、调整两个触发阈值、登记真实发射；不能改分账比例、不能提走金库、不能替换子币模板或已绑定池。
- **dividend authority**：只能提交分红 Merkle root 和开轮；不能单独转走金库，持有人仍须凭 proof 申领。主网应使用硬钱包或可轮换多签。
- **ops_dest**：只是运营金库唯一接收地址；主网应使用多签。多签负责收款后的支出治理，不等于 keeper 热钥。
- **dev beneficiary**：初始化后不可轮换，释放时间和总额固定。

## 构建与验证

```bash
cd /mnt/d/flpwe3/flp-treasury
source ~/.cargo/env
anchor build
anchor test
```

构建产物为 `target/deploy/flp_treasury.so` 与 `target/idl/flp_treasury.json`。部署后必须重新验证源码、Program ID、Config、官方 DBC 模板、池绑定与权限；本仓库的本地修改不代表已部署或已烧升级权。
