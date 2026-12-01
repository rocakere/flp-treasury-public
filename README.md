# FairLaunch Protocol (FAIR) · flp-treasury

Solana 公平发射协议的链上钱库程序（Anchor）。官网：<https://fairbackers.com> · 白皮书：<https://fairbackers.com/whitepaper> · 官方 X（Twitter）：[@fairbackers](https://x.com/fairbackers)

收税 → 拆桶（40 销毁 / 30 分红 / 20 加池 / 10 运营）→ 分红 merkle 申领 → 买入销毁 → 加池并永久锁 LP。
**比例、上限、释放曲线是编译期常量；可变面只有两个触发阈值与三个收款地址，且都必须现任持有者签名（见 `IMMUTABILITY.md` 第五节）。无暂停、无迁移、无增发 / 冻结 / 白名单；主网上线后升级权烧 None。**

> 本仓是**去密钥公开镜像**：只含源码与配置，不含任何 keypair / `.env` / `keys/` / 日志。
> 指令逐条权限边界与常量表见 [`IMMUTABILITY.md`](./IMMUTABILITY.md)；keeper 自动化源码见 [`keeper/`](./keeper)。

## 当前部署与可验证锚点

| 项 | 值 |
|---|---|
| Devnet Program ID | `HC1tsAyxoFKbtP1J4zXqHFHyC6QZkLYw4MVPAqp7Nzy4` |
| Devnet 链上 program hash（`solana-verify get-program-hash`） | `0b7caaafdf757ea4699ac917d78191a9537b144a214b111116b6be0031368db5` |
| Devnet 链上字节码 sha256（`solana program dump` 实测） | `7C85790CA1B046762F58D7EC786C4660F06620D1027D93BD6E88F44E82B443F2`（728672 字节，含 loader 分配的尾部零填充） |
| 可验证构建（devnet 绿标） | 冻结算源 commit `ea99a55` → Docker `solanafoundation/solana-verifiable-build`（Solana v4.2.0）构建 → 产物 565,976 B，executable hash = `0b7caaaf…` = **链上 program hash** |
| 构建产物 sha256 | `A7AF1578EAC27A89F797728266C85E3896DCC116EE18AFCAEEAB6DFADCC9448C` |
| 升级交易（slot 527973339） | `brzGwpAu5X48oGJgaQSj1rRojdSuQBf2gNdoXAw43xYpYki9Mm5knaZQm75dzWhD3RPAuvE6ycmDVrNnFdguDZA` |
| 链上验证记录 PDA（repo + commit + 部署 slot） | `9gFyXVXy4GdLPQWHA9KawFWgZJqhTxKCnUG8yF6dwBbc` |
| FAIR logo 永久 uri（Arweave） | `https://arweave.net/2fE6AzPyhF7j4MHZ8QSNhcVNzpVHMLp5NwJatEbsUPQt`（image/png，sha256 `1fb2ce3904403e3d91be72a7c06f21e257723c12e96873aed66736ab8d3b80b7`） |
| 主网 Program ID | 待发射（发射后在此公布，并附 solana-verify remote job 结果与烧权签名） |

**核验方式（任何人可复现）**

```bash
solana -u <rpc> program dump HC1tsAyxoFKbtP1J4zXqHFHyC6QZkLYw4MVPAqp7Nzy4 dump.so
sha256sum dump.so   # 应等于上表链上字节码 sha256（注意：dump 含尾部零填充，program hash 请用 solana-verify 取）
solana-verify get-program-hash -u <rpc> HC1tsAyxoFKbtP1J4zXqHFHyC6QZkLYw4MVPAqp7Nzy4   # 应为 0b7caaaf…
solana -u <rpc> program show HC1tsAyxoFKbtP1J4zXqHFHyC6QZkLYw4MVPAqp7Nzy4   # 主网烧权后 Authority: none
```

本地重建并比对（会从本仓 clone + 用同一 Docker 镜像构建，与上表 hash 对齐）：

```bash
solana-verify verify-from-repo --commit-hash ea99a55 --library-name flp_treasury \
  --program-id HC1tsAyxoFKbtP1J4zXqHFHyC6QZkLYw4MVPAqp7Nzy4 -u <rpc> \
  https://github.com/rocakere/flp-treasury-public
```

内部审计与 22 条链上回归：见 [`AUDIT.md`](./AUDIT.md)（明确标注 internal，第三方审计 pending）。
solana-verify 的远程 worker 目前只接主网，因此 devnet 的“绿”由 **本地确定性重建 + 链上字节比对 + 链上验证 PDA** 三件套构成；主网会跑 remote job 并公布 job 结果。

## 目录

- `programs/flp-treasury/src/lib.rs` — 全部链上逻辑（常量即规则）
- `keeper/` — 回购 / 分红 / 加池 / mint 磨池机器人源码 + systemd service（不含 `.env`）
- `IMMUTABILITY.md` — 不可变承诺、19 条指令权限表、常量表、自证命令
- `OPS.md` — 运营 / 轮换边界说明

## 许可与联系

源码公开供核验与审计。安全报告：@rocake118（Telegram）。