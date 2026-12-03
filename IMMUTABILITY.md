# FAIR · 不可变性与权限清单

> 本文对应当前源码，不代表任何旧 Devnet / Mainnet 字节码已经包含这些约束。部署后必须重新做源码验证和链上账户核验。

## 不可由运营修改的经济规则

- 母币税：销毁 40% / 分红 30% / 加池 20% / 运营 10%。
- 子币税：85% 发币时二选一（创作者钱包／FAIR 加池金库）＋发射后一次性第三出口（`set_token_fee_route`，creator 签名、不可逆）/ FAIR 回购销毁 10% / FAIR 加池 5%。
- 加池链上护栏（编译期常量）：单次 ≤20 SOL、两次调用间隔 ≥1500 slot、已实现滑点 ≤3%（按池内储备常数积推算）；distributor 热钥泄露也无法突破。
- 曲线 1.5%、迁移后 0.5%，仅交易侧收 SOL；不使用 Token-2022 TransferFeeConfig，普通转账免费。
- 母币 dev 固定 5%，180 天 cliff 后分 10 期、每 30 天一期，第 480 天释放完；子币零预留。
- 加池没有累计 FAIR 上限，没有 `fair_added_to_pools`，没有 `sweep_liquidity`。
- 所有新增 LP 永久锁定；合约无撤池、解锁或转移 position NFT 的入口。
- 程序没有增发、拉黑、暂停、关闭金库或任意提款指令。

## 永久状态与绑定校验

- `launch_dbc_config` 在 `initialize_config` 写入；子币 curve setter / binder 都要求等于它。
- DBC pool 必须由官方 config、SOL/WSOL 与子币 mint 推导，owner 为 canonical DBC，base mint 与 pool creator 必须匹配。
- DAMM pool 必须由规范 migration config 与排序后的 mint 对推导，owner 为 Config 固定的 CP-AMM，token A/B 必须完整匹配、collect fee mode 为 OnlyB，且池 `creator` 字段必须等于 DBC 迁移权威（FhVo3…）——抢蹲同一 PDA 自建池会被拒。
- 母币 curve 另校验 pool creator = Config PDA、base mint = FAIR。
- 所有 curve / pool 绑定均只能写一次，之后不能重绑。
- `record_launch` 金额从已绑定 DBC pool 的 quote reserve 读取，LaunchReceipt PDA 防止同 mint 重复计数。

## 明确存在的可变面

| 项目 | 当前权限 | 影响边界 |
|---|---|---|
| 分红门槛、加池门槛 | distributor | 只能调整触发时间，必须大于 0；不能改比例或收款地址 |
| distributor | 当前 distributor |  keeper 地址轮换；不影响金库所有权 |
| ops_dest | 当前 ops_dest | 运营收款地址轮换；主网应为多签 |
| dividend authority | 当前 dividend authority | 分红签名权轮换；主网应为硬钱包或多签 |
| 子币 85% 外接路由 | creator，发射后一次性绑定 | 只能首次设置；目标须含数据、非 executable、owner 非 system program，之后不可改；绑定失败回落 tax_dest |

`dev_beneficiary` 不在轮换范围内。`launch_dbc_config`、已绑定的 curve / pool、分账比例与 dev 释放曲线均没有 setter。

## 分红信任边界

链上负责轮次、root、available/outstanding、Merkle proof 与防重复领取；持币快照由链下脚本生成，不能把链下脚本描述成“合约自动读取全部钱包”。

快照脚本必须：

1. 使用同一 RPC context slot 的完整 Token-2022 账户集合；读取失败、上下文不一致或分页失败就停止。
2. 排除协议地址、池子以及 off-curve PDA；不采用 `largestAccounts` 或最近 500 条转账作为降级分配。
3. 过滤低于 0.005 SOL 的份额，校验 `sum(claims) == posted amount`，每轮独立归档。
4. dividend authority 签名前核对 round、root、amount；官网申领前再从链上 RoundState 核对相同字段。

## 密钥职责

- **distributor / keeper 热钥**：只用于自动加池、两个阈值和真实发射登记。即使泄露，也不能直接提走金库，但可干扰运营节奏，仍须最小余额、监控与轮换预案。
- **dividend authority**：主网不得与 keeper 共用热钥；前期可硬钱包，后期可轮换多签。
- **ops_dest**：主网多签，负责资金到达后的支出治理。
- **program upgrade authority**：只有完成构建复现、源码绿标、初始化核验与全链路回归后，才能按最终发布决策处置；本地源码修改本身不构成“已冻结”。

## 可复核命令

```bash
grep -n "pub fn" programs/flp-treasury/src/lib.rs
grep -n "FAIR_ADD_CAP\|fair_added_to_pools\|sweep_liquidity" programs/flp-treasury/src/lib.rs
anchor build
anchor test
```

第二条应无输出。最终链上验收还需核对 ProgramData、Config、DividendAuth、官方 DBC 模板及实际 DAMM 池，不能仅依赖源码 grep。
