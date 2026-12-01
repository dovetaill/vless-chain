# Chain Panel (`vless-chain` v0.2.84) 系统级审查总览与决策清单

> **审查基线**：`/home/wwwroot/vless-chain` · `HEAD = b4b2382`（`v0.2.84`）
> **审查方式**：Antigravity (AGY) 全链路源码直读（数据面 / 控制面 / 运维升级 / 前端交互四路专项） + Codex CLI（只读沙箱交叉审查）互审互验
> **实施状态**：已按本目录文档完成全部 5 个批次落地、反过度防御复审及隔离回归验证。

---

## 文档目录导航

1. **[01-原因分析.md](file:///home/wwwroot/vless-chain/docs/system-review-v0.2.84/01-原因分析.md)**：全部已核实漏洞、可用性死锁、性能瓶颈、冗余代码与交互缺陷的源码级根因、触发路径及影响范围（精确到 `文件:行号`）。
2. **[02-演进计划.md](file:///home/wwwroot/vless-chain/docs/system-review-v0.2.84/02-演进计划.md)**：严格遵循 [AGENTS.md](file:///home/wwwroot/vless-chain/AGENTS.md) 可用性与恢复优先原则的五阶段演进路线图、优先级排序与兼容矩阵。
3. **[03-技术方案.md](file:///home/wwwroot/vless-chain/docs/system-review-v0.2.84/03-技术方案.md)**：最小完整改动方案、单一事实源合并架构、新增高价值功能设计，以及**反过度防御硬性红线**。
4. **[04-实施与验收手册.md](file:///home/wwwroot/vless-chain/docs/system-review-v0.2.84/04-实施与验收手册.md)**：按批次拆解的文件级改动清单、AGY 指挥与复审 Codex 工作流，以及隔离环境全量回归验收标准。

---

## 一、AGY × Codex 互审互补摘要

本次审查特意排除了工作区未跟踪旧文件 `CODEX-CODE-AUDIT.md`（生成于 `a6c5f1f` 大清理与 `148240e` 新功能之前）的过期结论，全部以当前 `v0.2.84` 源码为准互相校验：

- **双方共同锁定并交叉印证的核心高危项**：
  1. **`v0.2.84` 在线客户端 IP 限制的归因失真与全线串行阻塞**（[gateway.rs](file:///home/wwwroot/vless-chain/panel/src/gateway.rs#L641-L905)）：计量桥凭时间窗猜测来源 IP，导致并发探测可抢占已验证名额并驱逐真实用户，且未开启 IP 上限的线路也被迫承受每包 `25ms` 串行等待。
  2. **公网订阅拉取（含过期/被拒请求）触发整库 JSON 同步 `fsync` 写放大与设备槽位异常**（[delivery_api.rs](file:///home/wwwroot/vless-chain/panel/src/delivery_api.rs#L157-L234)）。
  3. **统一 443 (`chain-ingress`) 升级与内核升级的 `2.5s vs 6s` 竞态必败及误触发 `core_blocked`**（[upgrade.rs](file:///home/wwwroot/vless-chain/panel/src/ctl/upgrade.rs#L440)、[cores.rs](file:///home/wwwroot/vless-chain/panel/src/ctl/cores.rs#L1054)、[lifecycle.rs](file:///home/wwwroot/vless-chain/panel/src/ctl/lifecycle.rs#L628-L646)、[runtime.rs](file:///home/wwwroot/vless-chain/panel/src/runtime.rs#L568-L573)）。
  4. **`.core-pending.json` 存在时程序修复在收尾 `finish_update -> prune_locked` 报错失败**（[lifecycle.rs](file:///home/wwwroot/vless-chain/panel/src/ctl/lifecycle.rs#L808-L813)、[upgrade.rs](file:///home/wwwroot/vless-chain/panel/src/ctl/upgrade.rs#L771-L774)）。
  5. **内核预检失败丢弃 `check.log` 真实报错上下文**（[cores.rs](file:///home/wwwroot/vless-chain/panel/src/ctl/cores.rs#L829-L850)）与 **`GET /api/state` 持全局锁重复全量编译**（[chain-panel.rs](file:///home/wwwroot/vless-chain/panel/src/bin/chain-panel.rs#L434)）。
- **AGY 专项深挖补充的关键盲区**：
  - `same_listeners` 漏归一化 `multiplier`、`resource_ids` 与 `access_policy` 其余字段，导致**每日规则自动更新、域名白名单调整、套餐绑定均误杀整个节点的 Xray/Mihomo 进程并断流 6 秒**（[gateway.rs](file:///home/wwwroot/vless-chain/panel/src/gateway.rs#L2225-L2237)）。
  - `core_verification` 未携带 `access_policies` 且未避开已满 `max_client_ips`，导致开启严格白名单、禁 UDP 或单 IP 在线的健康线路在内核升级验收时**被自动误判 `core-reject` 回滚**（[core_verification.rs](file:///home/wwwroot/vless-chain/panel/src/core_verification.rs#L159-L190)、[fleet_api.rs](file:///home/wwwroot/vless-chain/panel/src/fleet_api.rs#L378-L404)）。
  - `core-reject`（验收未通过保留 Agent 分支）误调用 `share_panel`，反而重启面板并将面板切到被拒绝的内核（[cores.rs](file:///home/wwwroot/vless-chain/panel/src/ctl/cores.rs#L903-L906)）。
  - ACME 自动续期更新磁盘软链后**从未重载/通知运行中的 Xray (`VLESS+TLS`) 与 Mihomo (`Hysteria2`/`TUIC`) 内存证书**，且 `tls-live` 绝对软链导致 **`chainctl backup --component agent` 100% 报错崩溃**（[website.rs](file:///home/wwwroot/vless-chain/panel/src/website.rs#L150-L183)、[operations.rs](file:///home/wwwroot/vless-chain/panel/src/ctl/operations.rs#L20-L40)）。
  - 纯流量客户套餐（无速率上限）因 `maybe_prefetch` 漏判 `rate.is_some()` 每 9 秒触发一次整库 `fsync`（[resources.rs](file:///home/wwwroot/vless-chain/panel/src/resources.rs#L599-L610)）。
  - 前端 `Fleet` 批量维护缺 502/断连原任务恢复、多机内核确认 `localStorage` 单槽位互相覆盖、`OrderDialog` 报价变更后无取消按钮自锁、IP+手动 PEM 证书漏填 SNI 等交互缺陷。
- **Codex 交叉审查补充与纠偏的关键点**：
  - **补充**：`chainctl maintenance` 启动时在获取监听锁/校验 socket activation **之前**就将运行中任务刷为 `unknown` 并删除 `work-*`（[maintenance.rs](file:///home/wwwroot/vless-chain/panel/src/ctl/maintenance.rs#L379-L460)）；总控解绑 `revoke` 与 SSO 票据 `exchange` 签发委托管理员会话存在竞态（[fleet_api.rs](file:///home/wwwroot/vless-chain/panel/src/fleet_api.rs#L271-L290) vs [L446-L473](file:///home/wwwroot/vless-chain/panel/src/fleet_api.rs#L446-L473)）；混部 `v0.2.83` Agent 因 `gateway_version == 2` 未变而静默忽略 `max_client_ips` 却回报“已同步”；同节点多跳 443 冲突依赖线路 ID 排序（[compiler.rs](file:///home/wwwroot/vless-chain/panel/src/compiler.rs#L408-L454)）；`Book.clients` 删除线路后永不回收内存（[gateway.rs](file:///home/wwwroot/vless-chain/panel/src/gateway.rs#L782)）。
  - **重要纠偏（避免误删）**：核实确认 `scripts/legacy-native.py` 仍在发行流程中承担 pre-`v0.2.62` Python 旧安装升级转交（`execv` 到 `chainctl`），`panel/docs/images/` 现存 4 张截图均被根 `README.md` 引用（真正只需从服务器安装包 `release.rs` 拷贝列表中排除 `docs/images` 与 `docs/releases`，而非从 Git 删除）；`e107174` 已修复 VPC HTTP-01 本机回环自检，`a6c5f1f` 已放开 Landlock ABI 1/2。

---

## 二、全景问题与机会矩阵

| 维度 | 统计 | 核心代表项 |
| --- | :---: | --- |
| **潜在漏洞与缺陷** | **22 项**（P0: 7 · P1: 9 · P2: 6） | IP 归因错位与 25ms 串行阻塞、统一 443 升级竞态误封锁、`.core-pending.json` 尾步报错、`core_verification` 误回滚、维护进程无锁毁任务、总控撤权竞态、4096 桶限流反向锁死、公网订阅与 9s 租约 `fsync` 风暴、Xray/Mihomo 续期不重载证书、Agent 备份软链崩溃 |
| **删除 / 合并 / 精简** | **14 项** | 删除废弃 `gateway::relay` 与 Xray `hysteria` 死分支、删除零读取的 `*_version` 字段、删除 `app.delegated_sessions` 独立锁表（并入 `Session`）、合并 6 处 `applied` 视图与双套热补丁调度、合并操作审计落盘（省去二次整库 `fsync`）、排除发行包内无用历史文档/截图、拆分精简 `fleet.tsx`（3,499 行）与 `App.tsx` 内联 `#nodes` 页 |
| **现有功能改进** | **12 项** | `same_listeners` 完整热更新免重启、多跳严格白名单保留域名防 DNS 污染、订阅支持编辑 `line_ids` + 单设备解绑 + `Subscription-Userinfo` 流量头、SQLite 高频状态按表拆分与 `Job` 历史瘦身、GitHub Release API 缓存与防限流、共享套餐纳入到期/额度监控告警 |
| **高价值新增功能** | **7 项** | 多客户端订阅格式自适应（Mihomo / Base64 URI / Sing-box）、面板+Agent+证书一致性备份与 `chainctl restore` 一键恢复、现有 Cloudflare DNS-01 证书能力打通 CLI/Web、`chainctl doctor/status` 深度诊断、操作审计与会话管理界面、节点迁移/替换入口向导、客户套餐分入口预留明细展示 |
| **明确拒绝的过度设计** | **6 项** | 拒绝引入 Redis/外部数据库、拒绝浏览器指纹/复杂设备画像、拒绝离线超时自动回收已授字节额度、拒绝给全系统硬设最低 Linux 内核版本门槛、拒绝验收通过自动清除非本任务的 `core_blocked`、拒绝重型在线支付网关 |

---

## 三、实施前需你拍板的 6 个关键决策项

在阅读后续四份详细文档时，请重点确认以下 6 个边界选择（默认推荐方案已标出）：

- [ ] **决策 1（在线客户端 IP 限制架构）**：推荐采用**“已验证 IP 独立快路径 + 未验证新 IP 隔离握手通道 + IPv6 `/64` 前缀归一”**（未开限制零开销；已验证客户永不被扫描器阻塞；彻底消除未验证扫描包抢占已验证连接名额）。
- [ ] **决策 2（SQLite 存储演进粒度）**：推荐**最小渐进拆分**——保留主配置 `state(id=1)` 兼容现有备份与迁移，仅将高频变化的**订阅客户端记录**、**资源/套餐配额账本 (`allocations`)**、**操作审计 (`operator_audit`)** 拆为同库独立表，并在 `Job` 结束后清理多 MB 的 `before/target` 配置副本（不搞整库 ORM 重写）。
- [ ] **决策 3（订阅多格式与编辑能力）**：推荐在现有 `/subscription/{token}` 上支持**编辑关联线路 `line_ids`、单设备解绑、`Subscription-Userinfo` 响应头，以及 `?format=mihomo|uri|singbox`（默认按 UA 自动识别或兼容现有 Mihomo YAML）**。
- [ ] **决策 4（`scripts/legacy-native.py` 与发行包瘦身）**：推荐**保留 Git 中的 `legacy-native.py` 与 4 张 README 截图**，仅在 `release.rs` 打包服务器发行包时停止把 `panel/docs/images/` 和 53 个历史 `panel/docs/releases/*.md` 塞进 `.tar.gz`（修正 `panel/docs/advanced.md` 文案使其与实际行为一致）。
- [ ] **决策 5（备份与恢复补齐范围）**：推荐修复 `tls-live` 软链导致的 Agent 备份崩溃，并新增**`chainctl backup --all` 与 `chainctl restore`**（统一打包/恢复 Panel + Agent 账本 + ACME 证书 + 统一 443 配置）。
- [ ] **决策 6（Cloudflare DNS-01 证书能力）**：仓库中已写好并带单测的 `panel/src/acme/cloudflare.rs`（287 行）目前因旧 Python 入口移除而处于断联状态——确认是**正式接入 `chainctl` / Web 自动证书选项**（解决 80 端口被封/NAT/通配符证书痛点），还是直接删除该死模块？
