# Chain Panel 吸收 3x-ui 实用特性与保持极简体验 —— 规划总览

> **当前阶段**：用户已拍板按全部默认推荐方案实施；**P0 → P1 → P2 → P3 四个阶段前后端开发、前端构建、Rust 全量单元/集成测试及 AGY × Codex 对抗性交叉审计修复均已完成**（严格遵循 `AGENTS.md`，未触碰生产实例、未推送 Git 标签）。

---

## 文档目录导航

1. **[01-原因分析.md](file:///home/wwwroot/vless-chain/docs/3xui-feature-integration-plan/01-原因分析.md)**：`3x-ui` 复杂难用的 4 大病根、18+8 项特性全量逐项对标（哪些已有、哪些该缝合、哪些坚决拒绝）及互审锁定的 **6 个源码级陷阱**（精确到 `文件:行号`）。
2. **[02-演进计划.md](file:///home/wwwroot/vless-chain/docs/3xui-feature-integration-plan/02-演进计划.md)**：保持「3 秒建代理」不变的四条极简铁律、P0→P3 四阶段渐进路线图与混合版本平滑升级策略。
3. **[03-技术方案.md](file:///home/wwwroot/vless-chain/docs/3xui-feature-integration-plan/03-技术方案.md)**：10 项入选能力的前后端数据模型、协议/网关/统一 443/订阅门户/API 契约，以及 **8 条反过度防御硬性红线**。
4. **[04-实施与验收手册.md](file:///home/wwwroot/vless-chain/docs/3xui-feature-integration-plan/04-实施与验收手册.md)**：按 4 个阶段精确到文件级的改动清单、AGY 指挥与复审 Codex 规范，以及遵循 [AGENTS.md](file:///home/wwwroot/vless-chain/AGENTS.md) 的隔离回归验收矩阵。

---

## 一、全景取舍速览（做与不做一目了然）

| 分类 | 核心项目 | 结论与体验设计 |
| --- | --- | --- |
| **已有且更优**<br>*(不重复造轮子)* | • 8 大核心协议（含 VLESS REALITY/XHTTP、SS2022、HY2、**内置 TUIC v5 + BBR**）<br>• 多跳链式出网、UA 自适应三格式订阅、`x-hwid` 设备数限制<br>• `v0.2.86` 三仓规则自动同步 + 链式出口国家识别懒人分流<br>• 非 root 用户态在线 IP 限制、多机总控、深浅色主题、REALITY 探测、BBR 调优 | **直接沿用现有成熟底座**，不堆叠重复入口 |
| **精选缝合**<br>*(分 P0–P3 四批落地)* | 1. **公网发布地址/端口覆盖**（NAT 端口映射 / CDN 优选域名，自动闭合 `/query` 与探测）<br>2. **浏览器可视化订阅门户页**（扫码 + 一键唤起客户端 + 流量进度，**零占设备槽**）+ **订阅节点调序**<br>3. **本机与跨节点一键克隆代理**（自动重生成 UUID/密码/端口，剥离旧账务）<br>4. **统一 443 扩围**（`Trojan/VMess + TLS` 一键共用 443，修复 `_ingress` 快路径）+ **WebSocket (WS) 传输**<br>5. **在线 IP 限制的受信任地址/网段豁免**（支持 `/128` 精确与 CIDR 豁免，原位热更新）<br>6. **一键重置当期流量** + **一次性总流量包（跨月不清零）** + **最近实际传输时间 (`last_active_at`)**<br>7. **WireGuard / WARP / AmneziaWG `.conf` 一键解析导入** + **链式末端主备故障转移组 (`Failover`)**<br>8. **单线「首次连接激活计期 (`Start on First Use`)」** + **到期/耗尽一键预览批量停用**<br>9. **轻量静态 PWA 桌面/手机主屏安装**（零缓存污染）<br>10. **窄作用域可过期 `Bearer` 自动化 API Token + 内置 `curl` 速查** + **Discord/通用 Webhook、登录告警、TG 只读查询、线路证书 Cloudflare DNS-01** | **主表单零新增必填项**：全部收纳于高级折叠区、快捷菜单或按三档工作视图渐进披露 |
| **坚决拒绝**<br>*(防止变成 3x-ui)* | • `Fail2ban + iptables + access.log`（已有零特权 `gateway.rs` 内存限流）<br>• `PostgreSQL` 双数据库（破坏单机自包含 SQLite 离线自治与原子备份）<br>• 服务端入站 `AmneziaWG` / `TUN` / `MTProto` / `mKCP` / 裸端口转发（突破双核安全边界或特权沙箱）<br>• 裸 Xray JSON 模板、手填 `fallbacks.xver`、手写 `inboundTag -> outboundTag` 路由表<br>• 「Inbound → 多 Client 子表」嵌套模型、14 国机翻包、第三方逆向免费 WARP 黑盒发号器 | **从根源斩断配错率高、权限过重与界面臃肿的设计** |

---

## 二、AGY × Codex 互审提前排掉的 6 个关键隐患

1. **防内部链式绕行 CDN**：定位 [compiler.rs:599-606](file:///home/wwwroot/vless-chain/panel/src/compiler.rs#L599-L606) `line:*` 引用原先直接复用了客户端 `share()`，方案明确拆分 `public_endpoint` 与 `internal_endpoint`，并经 AGY 反过度防御裁剪：`/query` 直接由纯函数实时计算「公网端点 + 内部端点」双候选指纹，零冗余数据库状态。
2. **修复统一 443 快路径漏发路由**：定位 [runtime.rs:746-757](file:///home/wwwroot/vless-chain/panel/src/runtime.rs#L746-L757) `limits_only` 快路径未比对 `_ingress`，扩围 Trojan/VMess 统一 443 前先补齐该一致性校验。
3. **无停机解决双库流量水位复活**：针对 `traffic.db` 与 `line-quota.db` 双账本（[quota.rs:50](file:///home/wwwroot/vless-chain/panel/src/quota.rs#L50)），通过推进 `Limits.quota_reset_at` 与单一 `effective_cycle()` 函数切换全新预留周期键，免重启 Agent、免改表结构即可干净清零且重启不复活。
4. **IPv6 `/128` 精确豁免不被 `/64` 折叠吞没**：在 [rules.rs:257](file:///home/wwwroot/vless-chain/panel/src/rules.rs#L257) 归并 `/64` 之前匹配豁免网段，并让 `core_verification` 改读实际占槽数。
5. **浏览器看订阅门户零占设备槽**：在 `authorize_pull` 之前分流普通浏览器 `Accept: text/html` 请求，即使设备槽已满仍可扫码查看。
6. **计费资源组与高可用出口组严格正交**：不混用承担计费预算的 `Resource.members`，新增独立轻量的 `ExitGroup` 承载链式末端主备回退。

---

## 三、实施前请你拍板的 5 个确认项

以下均已给出兼顾简洁度与实用性的默认推荐方案；若认可默认方案，直接回复即可从 **阶段一（P0）** 开始按序推进，也可任意增删调整：

- [x] **确认 1（分批推进节奏）**：已按 **[02-演进计划.md](file:///home/wwwroot/vless-chain/docs/3xui-feature-integration-plan/02-演进计划.md)** 的 **P0 → P1 → P2 → P3 四个阶段全部落地并完成回归验收**。
- [x] **确认 2（CDN 传输协议范围）**：已上线 **`VLESS / Trojan / VMess + WebSocket (WS) + TLS`**（含统一 443 `_ingress` 快路径修复与客户端三格式订阅导出）。
- [x] **确认 3（WARP / AmneziaWG 接入形态）**：已上线 **WireGuard / WARP / AmneziaWG `.conf` 与 `wireguard://` 解析导入 + 链式末端主备回退 / 自动测速高可用组 (`ExitGroup`)**，并通过真实 Mihomo 内核 `-t` 配置校验。
- [x] **确认 4（首次连接激活卡适用范围）**：已上线 **单线独立租赁自定义天数卡（1–3650 天）+ 首次连接激活计期 (`Start on First Use`) + 到期/耗尽一键批量停用**（含准入后激活原子刷盘与自动探测跳越保护）。
- [x] **确认 5（Telegram Bot 定位）**：已上线 **窄作用域可过期自动化 API 令牌 (`cat_...`) 与内置速查 + HTTPS Webhook / Discord 通知 + 异步登录安全提醒 + 可选单消费者 Telegram 只读巡检命令（`/status`、`/nodes`、`/expiring`）+ 线路 Cloudflare DNS-01 自动证书（含通配符证书支持）**。
