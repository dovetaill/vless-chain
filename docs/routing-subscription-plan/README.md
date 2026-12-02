# Chain Panel 懒人分流整合、自定义模块与多客户订阅系统 —— 规划总览

> **当前阶段**：已完成源码调研、在用配置与三方仓库实测审计、AGY × Codex 只读交叉审查及全套设计文档输出（**工作区业务源码尚未做任何修改，待你审阅拍板后按批次实施**）。

---

## 文档目录导航

1. **[01-原因分析.md](file:///home/wwwroot/vless-chain/docs/routing-subscription-plan/01-原因分析.md)**：现有面板能力边界、你在用配置 `home-20260912.yaml` 的首匹配遮蔽缺陷、三大仓库（36 万+条规则）重叠与脏数据实测根因。
2. **[02-演进计划.md](file:///home/wwwroot/vless-chain/docs/routing-subscription-plan/02-演进计划.md)**：分四个独立可验收阶段的演进路线图、存量订阅零中断兼容策略与定期自动更新机制。
3. **[03-技术方案.md](file:///home/wwwroot/vless-chain/docs/routing-subscription-plan/03-技术方案.md)**：三仓清洗整合架构、双模下发（面板托管 Provider vs 单文件离线内联）、可复用积木模块、链式出口国家自动识别 + 网页/极客 YAML 双端同步编辑、极简/复杂模板动态生成算法，以及 **8 条反过度防御硬性红线**。
4. **[04-实施与验收手册.md](file:///home/wwwroot/vless-chain/docs/routing-subscription-plan/04-实施与验收手册.md)**：按 4 个批次精确到文件级的改动清单、AGY 指挥与复审 Codex 规范，以及基于真实 `mihomo -t` 内核的隔离验收矩阵。

---

## 一、核心发现摘要（AGY 实测 × Codex 交叉审查互补结论）

1. **定位到你现用 `home-20260912.yaml` 的真实遮蔽问题**：
   - 你定义了 `Claude` 与 `OpenAI` 两个独立防漂移策略组，但因第 `275–626` 行 `VPSDance/global.yaml -> 手动切换` 排在前面，`claude.ai`、`api.anthropic.com`、`openai.com` 全部提前命中了 `手动切换`，导致第 `2546`、`3010` 行的专属组规则被遮蔽失效。新方案通过**按服务拆分前置（`openai`/`anthropic` 先于 `global`）**彻底修复。
2. **三大规则仓库实测规模与必须清洗的跨仓冲突**：
   - `Loyalsoldier/clash-rules` 13 个文件实测共 **361,101 条 / 9.27 MB**（单 `reject.txt` 即 20.8 万行 / 6.03 MB），不能塞进 SQLite 主状态 `state(id=1)`，也不宜盲目全量转写为 15MB 单文件内联；
   - `ClashRule/Rule/AI.yaml`（283 条）实测 **100% 是 `VPSDance` 的旧子集**；而 `ClashRule/Rule/ChatGPT.list` 混入了 `PROCESS-NAME,msedgewebview2.exe` 与 `gstatic.com`/`googleapis.com`/`cdn.cloudflare.net` 等公共后缀，直接合并会劫持微信/钉钉桌面端与正常 Google/Cloudflare 流量；`Custom_Proxy.list` 含无前缀裸域名 `bangumi.moe`，`Steam_Download.list` 的 `IP-CIDR` 缺 `no-resolve`；
   - `zzhc.vnet.cn`（电信自注册）同时存在于你的可选阻断、`ClashRule/Security.yaml` 和 `Loyalsoldier/reject.txt`——关闭该阻断开关时必须自动生成前置 `DIRECT` 放行例外，否则仍会被底层广告表静默拦截。
3. **关键源码级防踩坑结论（互审锁定）**：
   - **独立于服务端 `rules.rs`**：客户端分流中心与服务端网关严格白名单物理隔离，定时更新客户端规则绝不触发全网 Agent 配置重算；
   - **不触发“未发布”假状态**：`chain-panel.rs:547` 用 `old == l` 判断线路是否已发布，因此国家/地区覆盖独立存于可读可写的 `countries.yaml`，修改地区绝不把已发布线路变成“未发布草稿”；
   - **兼容 `chainctl backup`**：`operations.rs` 禁止数据目录出现非证书符号链接，规则快照统一使用普通版本文件，不建 `current` 软链；
   - **AGY 反过度防御纠偏**：驳回了“未知或名称推断国家的节点一律禁止进入 AI 组并默认塞入 `REJECT`”的过度严苛做法，改为**优先排入已确认非 `CN/HK/MO` 节点、未知地区节点保留可用、仅含受限节点时优雅回退并提示**，保障一键生成开箱即通。

---

## 二、实施前请你确认的 5 个关键偏好确认项

以下均已给出兼顾体验与稳定性的推荐默认方案；若你认可默认方案，直接回复即可按此推进，也可随时调整任一细节：

- [ ] **确认 1（默认下发形态）**：**推荐同时支持并默认采用「智能混合模式」**（自定义内网/阻断模块 + AI 分流直接内联在主 YAML，秒生效易排查；`Loyalsoldier` 36 万行大底表由面板自身 HTTPS `/ruleset/...` 托管下发，国内免翻墙直拉不卡 GitHub/jsDelivr，手机内存极省），同时保留一键切换为**「纯单文件精简内联模式（`home-20260912` ~450KB 零外部请求形态）」**供单文件下载或离线分发。
- [ ] **确认 2（内置自定义复用积木块拆分）**：**推荐从你的 `home-20260912.yaml` 默认预置 5 个可自由编辑/开关/克隆的模块**：① `🏢 办公内网直连 (齐鲁内网域名+网段+Fake-IP跳过，手机电脑通用)`、② `🔌 桌面端有线网卡绑定 (iNode + interface-name: 以太网，独立开关防手机报错)`、③ `🛡️ 运营商 DM 与 vivo 隐私统计阻断 (含 vivo 云账号保活 + 独立电信自注册开关)`、④ `🖥️ 远程桌面与 BT/网盘下载器直连`、⑤ `✨ 海外 AI 与开发工具特例补丁`；并支持你在界面或极客 YAML 中随时新增任意模块。
- [ ] **确认 3（国家自动识别与双端修改）**：**推荐采用「链式最终出口追溯（`sharon-hk-bage-uk` 自动归入英国 `GB`） + 内置离线轻量 GeoIP + 严格词边界词典」**，并以 `client-routing/countries.yaml` 为唯一事实源打通**网页国旗胶囊单击快改**与**极客 YAML 在线/终端编辑双向同步**。
- [ ] **确认 4（极简模板 vs 复杂模板预设）**：**推荐内置两套主力模板 + 支持无限新建客户专属模板**：
  - **极简防漂移模板**：`手动切换` + 可选 `自动选择` + 独立锁定出口 `Claude` / `OpenAI`（修复原遮蔽问题）；
  - **全能流媒体+国家地区分组模板**：按所选节点自动生成有节点的地区组（港/日/新/美/台/英/德/其他，**无该国节点自动隐藏不报错**）+ 可按需勾选的流媒体/AI/Telegram/GitHub/游戏/去广告分组。
- [ ] **确认 5（定时同步频率与上游镜像）**：**推荐默认每 24 小时后台自动同步整合三大仓库**（支持网页一键立即更新，任一源拉取失败自动保留上一版正常快照不断服），并支持在后台切换 GitHub Raw 直连或 jsDelivr 镜像源。
