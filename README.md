# FairLaunch Protocol (FAIR) · flp-treasury

Solana 公平发射协议的链上钱库程序（Anchor）。官网：<https://fairbackers.com> · 白皮书：<https://fairbackers.com/whitepaper>

收税 → 拆桶（40 销毁 / 30 分红 / 20 加池 / 10 运营）→ 分红 merkle 申领 → 买入销毁 → 加池并永久锁 LP。
**无 setter、无暂停、无迁移、无增发 / 冻结 / 白名单；主网上线后升级权烧 None。**

> 本仓是**去密钥公开镜像**：只含源码与配置，不含任何 keypair / `.env` / `keys/` / 日志。
> 指令逐条权限边界与常量表见 [`IMMUTABILITY.md`](./IMMUTABILITY.md)；keeper 自动化源码见 [`keeper/`](./keeper)。

## 当前部署与可验证锚点

| 项 | 值 |
|---|---|
| Devnet Program ID | `HC1tsAyxoFKbtP1J4zXqHFHyC6QZkLYw4MVPAqp7Nzy4` |
| Devnet 链上字节码 sha256（`solana program dump` 实测） | `dcecf83eb3469bddcf78596eae1f2317de5a79a046c84bc8190ee752f2c65179`（728672 字节） |
| 本镜像当前 commit | `c6e3a53`（sync: current contract source + keeper bots） |
| FAIR logo 永久 uri（Arweave） | `https://arweave.net/2fE6AzPyhF7j4MHZ8QSNhcVNzpVHMLp5NwJatEbsUPQt`（image/png，sha256 `1fb2ce3904403e3d91be72a7c06f21e257723c12e96873aed66736ab8d3b80b7`） |
| 主网 Program ID | 待发射（发射后在此公布，并附 solana-verify 绿标与烧权签名） |

**核验方式（任何人可复现）**

```bash
solana -u <rpc> program dump HC1tsAyxoFKbtP1J4zXqHFHyC6QZkLYw4MVPAqp7Nzy4 dump.so
sha256sum dump.so   # 应等于上表链上字节码 sha256
solana -u <rpc> program show HC1tsAyxoFKbtP1J4zXqHFHyC6QZkLYw4MVPAqp7Nzy4   # 主网烧权后 Authority: none
```

源码 ↔ 链上字节的**可验证构建**（solana-verify 远程构建比对）以**主网冻结 commit** 为准重新跑一次并公布绿标；
devnet 期间源码迭代快于升级节奏，历史 verify 产物不作为当前锚点。本地 `anchor build` 的 `.so` 哈希因工具链差异不等于链上哈希，**不要**拿本地哈希当锚点。

## 目录

- `programs/flp-treasury/src/lib.rs` — 全部链上逻辑（常量即规则）
- `keeper/` — 回购 / 分红 / 加池 / mint 磨池机器人源码 + systemd service（不含 `.env`）
- `IMMUTABILITY.md` — 不可变承诺、19 条指令权限表、常量表、自证命令
- `OPS.md` — 运营 / 轮换边界说明

## 许可与联系

源码公开供核验与审计。安全报告：@rocake118（Telegram）。