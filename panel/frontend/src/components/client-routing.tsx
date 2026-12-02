import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { Blocks, Copy, Download, FileCode2, FileSliders, Globe, Link, ListFilter, Pencil, Plus, RefreshCw, Search, Trash2 } from "lucide-react";
import { api } from "../api";
import type { PanelState, RoutingModule, RoutingPreview, RoutingProfile, RoutingSource, RoutingSources } from "../types";
import { CountryBadgePicker, CountriesYamlDialog } from "./country-picker";
import { loadRoutingProfiles } from "./access-dialog";
import { CopyButton, Field, Modal, download, errorText, stamp } from "./shared";
import { Badge } from "./ui/badge";
import { Button } from "./ui/button";
import { Input } from "./ui/input";

type Saved = () => Promise<void>;
type Catalog = { profiles: RoutingProfile[]; modules: RoutingModule[] };
const tabs = [
  ["wizard", "一键生成与订阅向导", Link], ["modules", "自定义规则模块", Blocks],
  ["profiles", "客户分流模板", FileSliders], ["sources", "三方规则库与定时更新", Globe],
] as const;
const stages: Record<RoutingModule["stage"], string> = {
  stage1_intranet: "内网与专线保护", stage2_direct_keep: "保活白名单与直连工具",
  stage3_block_patch: "隐私阻断与补丁", stage4_ai: "AI 分流", stage5_service: "专类业务",
};
const services: Record<string, string> = {
  ai: "AI 专线", youtube: "YouTube", netflix: "Netflix", disney: "Disney+", spotify: "Spotify", tiktok: "TikTok",
  bilibili: "Bilibili", bahamut: "巴哈姆特", emby: "Emby", telegram: "Telegram", discord: "Discord", github: "GitHub",
  microsoft: "微软服务", apple: "苹果服务", games: "游戏平台", adblock: "广告拦截",
};
const quickSwitches = { sticky_claude: "Claude 独立防漂移", sticky_openai: "OpenAI 独立防漂移", enable_geodata_rules: "启用 GeoData 规则" } as const;
const allSwitches = { ...quickSwitches, sticky_google_ai: "Gemini 独立防漂移", auto_test_group: "自动测速组",
  ai_cn_direct: "国内 AI 直连", ai_global_proxy: "海外 AI 走代理", clash_rule_patches: "ClashRule 补丁",
  adblock_reject: "广告拦截底表", apple_icloud_direct: "Apple / iCloud 直连", block_overseas_quic: "阻断海外 QUIC",
  dns_enabled: "内置 DNS", sniffer_enabled: "流量嗅探", ipv6: "IPv6", allow_lan: "允许局域网接入",
} as const;
const splitLines = (value: string) => value.split(/\r?\n/).map((s) => s.trim()).filter(Boolean);
const toggle = (ids: string[], id: string) => ids.includes(id) ? ids.filter((v) => v !== id) : [...ids, id];
const ruleCount = (m: RoutingModule) => m.rules.length + m.allow_rules.length + m.when_disabled_allow_rules.length;
const box = "min-w-0 space-y-4 rounded-xl border border-border bg-card p-4 sm:p-5";
const feedback = (message: string) => message && <p role="alert" className="break-words text-sm text-destructive">{message}</p>;
function Section({ title, children, action }: { title: string; children: ReactNode; action?: ReactNode }) {
  return <section className={box}><div className="flex flex-wrap items-center justify-between gap-2">
    <h3 className="font-semibold">{title}</h3>{action}</div>{children}</section>;
}
function DeliverySelect({ value, change }: { value: RoutingProfile["delivery_mode"]; change: (mode: RoutingProfile["delivery_mode"]) => void }) {
  return <Field label="下发模式"><select className="select" value={value} onChange={(e) => change(e.target.value as typeof value)}>
    <option value="HybridProviders">智能混合托管 [推荐]</option><option value="SingleFileInline">单文件离线懒人包</option>
  </select></Field>;
}
function Switches({ profile, change, quick }: { profile: RoutingProfile; change: (patch: Partial<RoutingProfile>) => void; quick?: boolean }) {
  return <div className="flex flex-wrap gap-2">{Object.entries(quick ? quickSwitches : allSwitches).map(([key, name]) => {
    const checked = profile[key as keyof typeof allSwitches];
    return <label key={key} className="flex cursor-pointer items-center gap-2 rounded-md border border-border px-2.5 py-1.5 text-sm">
      <input type="checkbox" checked={checked} onChange={(e) => change({ [key]: e.target.checked })} />{name}</label>;
  })}</div>;
}
function ModuleChoices({ modules, selected, change }: { modules: RoutingModule[]; selected: string[]; change: (ids: string[]) => void }) {
  return <div className="grid gap-2 sm:grid-cols-2">{modules.map((m) => <label key={m.id}
    className={`flex cursor-pointer items-start gap-2.5 rounded-lg border p-3 ${selected.includes(m.id) ? "border-primary/40 bg-primary/5" : "border-border"}`}>
    <input type="checkbox" className="mt-1" checked={selected.includes(m.id)} onChange={() => change(toggle(selected, m.id))} />
    <span className="min-w-0 space-y-1"><span className="block text-sm font-medium">{m.name}</span>
      <span className="block text-xs text-muted-foreground">{stages[m.stage]} · {ruleCount(m)} 条规则{m.platform === "desktop_only" && " · 仅桌面"}</span>
    </span></label>)}
    {selected.filter((id) => !modules.some((m) => m.id === id)).map((id) =>
      <Button key={id} type="button" variant="outline" onClick={() => change(toggle(selected,id))}>移除已失效模块 {id}</Button>)}
  </div>;
}

function Wizard({ state, saved, catalog, reload }: { state: PanelState; saved: Saved; catalog: Catalog; reload: Saved }) {
  const [baseId, setBaseId] = useState("preset-minimal");
  const [overrides, setOverrides] = useState<Partial<RoutingProfile>>({});
  const [rulesText, setRulesText] = useState<string>();
  const [name, setName] = useState("");
  const [selected, setSelected] = useState<string[]>(() => [
    ...state.lines.filter((l) => l.enabled).map((l) => "line:" + l.id),
    ...state.externals.map((e) => "external:" + e.id),
  ]);
  const [search, setSearch] = useState("");
  const [country, setCountry] = useState<string | null>(null);
  const [countriesOpen, setCountriesOpen] = useState(false);
  const [test, setTest] = useState({ domain: "", ip: "", process_name: "", port: "", network: "" });
  const [result, setResult] = useState<{ key: string; data: RoutingPreview }>();
  const [previewError, setPreviewError] = useState("");
  const [pending, setPending] = useState(false);
  const [error, setError] = useState("");
  const [link, setLink] = useState("");
  const issuedProfile = useRef<{ key: string; id: string } | null>(null);
  const base = catalog.profiles.find((p) => p.id === baseId) ?? catalog.profiles[0];
  const profile = { ...base, ...overrides, custom_rules: rulesText === undefined ? base.custom_rules : splitLines(rulesText) };
  const customized = JSON.stringify(profile) !== JSON.stringify(base);
  const patch = (data: Partial<RoutingProfile>) => setOverrides((old) => ({ ...old, ...data }));
  const rows = [
    ...state.lines.filter((l) => l.enabled).map((l) => ({ key: "line:" + l.id, member: l, type: l.published ? "自建线路" : "自建线路 · 待发布" })),
    ...state.externals.map((e) => ({ key: "external:" + e.id, member: e, type: "外部代理" })),
  ];
  const countries = new Map(rows.map(({ member: { country: c } }) => [c?.code ?? "", c]));
  const shown = rows.filter(({ member: m }) => (country === null || (m.country?.code ?? "") === country)
    && [m.name, m.country?.code, m.country?.name].join(" ").toLowerCase().includes(search.trim().toLowerCase()));
  const available = new Set(rows.map((r) => r.key));
  const active = selected.filter((key) => available.has(key));
  const checked = new Set(active);
  const members = {
    line_ids: active.filter((k) => k.startsWith("line:")).map((k) => k.slice(5)),
    external_ids: active.filter((k) => k.startsWith("external:")).map((k) => k.slice(9)),
  };
  const testQuery = Object.fromEntries(Object.entries(test).filter(([,v]) => v.trim()).map(([k,v]) => [k, k === "port" ? Number(v) : v.trim()]));
  const body = JSON.stringify({ profile, ...members, test_query: Object.keys(testQuery).length ? testQuery : undefined });
  // A country edit invalidates the preview even though the ordered IDs are identical.
  const routingKey = JSON.stringify(rows.filter((r) => checked.has(r.key)).map(({ key, member: m }) =>
    [key, m.name, m.country, "url" in m ? m.url : [m.access, m.hops, m.chain, m.published, m.share]]));
  const previewKey = body + routingKey;
  useEffect(() => {
    const controller = new AbortController();
    setPreviewError("");
    const timer = window.setTimeout(() => {
      api<RoutingPreview>("/routing/preview", "POST", JSON.parse(body), controller.signal)
        .then((data) => { if (!controller.signal.aborted) setResult({ key: previewKey, data }); })
        .catch((err) => { if (!controller.signal.aborted) setPreviewError(errorText(err)); });
    }, 350);
    return () => { clearTimeout(timer); controller.abort(); };
  }, [body, previewKey]);
  const preview = result?.key === previewKey ? result.data : undefined;
  const compileForDelivery = () => api<RoutingPreview>("/routing/preview", "POST", { profile, ...members });

  async function downloadYaml() {
    setPending(true); setError("");
    try {
      const compiled = await compileForDelivery();
      download((name.trim() || base.name) + ".yaml", compiled.yaml);
    } catch (err) { setError(errorText(err)); } finally { setPending(false); }
  }

  async function issue() {
    setPending(true); setError("");
    try {
      if (!preview) await compileForDelivery();
      let pid = base.id;
      if (customized) {
        const key = JSON.stringify([profile, name.trim()]);
        if (issuedProfile.current?.key !== key) {
          const created = await api<RoutingProfile>("/routing/profiles", "POST", { ...profile, id: "", name: name.trim() });
          issuedProfile.current = { key, id: created.id };
        }
        pid = issuedProfile.current.id;
      }
      const { path } = await api<{ path: string }>("/subscriptions", "POST", { name: name.trim(), ...members, routing_profile_id: pid });
      setLink(new URL(path, location.origin).href);
      await Promise.all([saved(), reload()]);
    } catch (err) { setError(errorText(err)); } finally { setPending(false); }
  }

  function chooseRegion(code: string) {
    setCountry(code); setSearch("");
    setSelected((old) => [...new Set([...old, ...rows.filter((r) => (r.member.country?.code ?? "") === code).map((r) => r.key)])]);
  }
  return <div className="grid items-start gap-4 xl:grid-cols-[minmax(0,3fr)_minmax(20rem,2fr)]">
    <div className="min-w-0 space-y-4">
      <Section title="订阅配置"><div className="grid gap-3 sm:grid-cols-2">
        <Field label="基础模板"><select className="select" value={base.id} onChange={(e) => { setBaseId(e.target.value); setOverrides({}); setRulesText(undefined); }}>
          {catalog.profiles.map((p) => <option key={p.id} value={p.id}>{p.name}</option>)}</select></Field>
        <DeliverySelect value={profile.delivery_mode} change={(delivery_mode) => patch({ delivery_mode })} />
      </div><Switches profile={profile} change={patch} quick /></Section>
      <Section title="选择节点" action={<Badge variant="secondary">已选 {active.length} / {rows.length}</Badge>}>
        <div className="flex items-center gap-2"><Search className="size-4 shrink-0 text-muted-foreground" />
          <Input aria-label="搜索节点或地区" placeholder="搜索节点或地区" value={search} onChange={(e) => setSearch(e.target.value)} /></div>
        <div className="flex flex-wrap gap-1.5" aria-label="按国家筛选并勾选">
          <Button type="button" size="sm" variant={country === null ? "secondary" : "outline"} onClick={() => setCountry(null)}>全部地区</Button>
          {[...countries].map(([code, c]) => <Button key={code} type="button" size="sm" variant={country === code ? "secondary" : "outline"}
            onClick={() => chooseRegion(code)}>{c?.flag ?? "🌐"} {c?.name ?? "未识别"}</Button>)}
        </div>
        <div className="flex flex-wrap gap-2"><Button type="button" size="sm" variant="ghost" onClick={() => setSelected([...new Set([...selected, ...shown.map((r) => r.key)])])}>全选当前列表</Button>
          <Button type="button" size="sm" variant="ghost" onClick={() => setSelected(shown.map((r) => r.key))}>仅选当前列表</Button>
          <Button type="button" size="sm" variant="ghost" onClick={() => setSelected([])}>清空选择</Button></div>
        <div className="max-h-72 divide-y divide-border overflow-y-auto">
          {shown.map(({ key, member, type }) => <div key={key} className="flex items-center justify-between gap-2 py-2">
            <label className="flex min-w-0 cursor-pointer items-center gap-2"><input type="checkbox" checked={checked.has(key)} onChange={() => setSelected(toggle(selected,key))} />
              <span className="min-w-0"><span className="block break-words text-sm font-medium">{member.name}</span><small className="text-muted-foreground">{type}</small></span></label>
            <CountryBadgePicker target={key} country={member.country} saved={saved} openYaml={() => setCountriesOpen(true)} /></div>)}
          {!shown.length && <p className="muted">没有符合条件的节点</p>}
        </div></Section>
      <Section title="积木模块"><ModuleChoices modules={catalog.modules} selected={profile.enabled_module_ids} change={(enabled_module_ids) => patch({enabled_module_ids})} />
        <Field label="额外自定义规则" hint="每行一条，按填写顺序匹配。"><textarea className="textarea mono" rows={3}
          placeholder="DOMAIN-SUFFIX,corp.example.com,DIRECT" value={rulesText ?? base.custom_rules.join("\n")} onChange={(e) => setRulesText(e.target.value)} /></Field></Section>
      <Section title="交付订阅">
        <Field label="客户 / 订阅名称" hint={customized ? "生成链接时会以此名称另存客户模板。" : undefined}><Input maxLength={120} value={name} placeholder="填写客户或订阅名称" onChange={(e) => setName(e.target.value)} /></Field>
        <div className="flex flex-wrap gap-2">
          <Button disabled={pending || !active.length || !name.trim()} onClick={() => void issue()}><Link />一键生成订阅链接</Button>
          <Button variant="outline" disabled={pending || !active.length} onClick={() => void downloadYaml()}><Download />直接下载懒人 YAML</Button>
        </div>{feedback(error)}</Section>
    </div>
    <Section title="实时预览与命中测试">
      <div className="grid gap-2 sm:grid-cols-2">
        {([["domain","域名"],["ip","IP 地址"],["process_name","进程名"],["port","目标端口"]] as const).map(([key,label]) =>
          <Field key={key} label={label}><Input value={test[key]} type={key === "port" ? "number" : "text"}
            min={key === "port" ? 0 : undefined} max={key === "port" ? 65535 : undefined}
            onChange={(e) => setTest({...test,[key]:e.target.value})} /></Field>)}
        <Field label="网络"><select className="select" value={test.network} onChange={(e) => setTest({...test,network:e.target.value})}>
          <option value="">任意</option><option>TCP</option><option>UDP</option></select></Field>
      </div>
      {feedback(previewError)}
      {preview ? <>
        {preview.match_result && <div role="status" className="space-y-1 rounded-lg bg-primary/10 p-3 text-sm">
          <p className="font-medium">第 {preview.match_result.index + 1} 条 → {preview.match_result.target}</p><code className="break-all">{preview.match_result.rule}</code></div>}
        <p className="text-sm">{preview.group_names.length} 个策略组 · {preview.rule_count} 条规则 · {preview.provider_count} 个 Provider</p>
        <div className="flex flex-wrap gap-1">{preview.group_names.map((g) => <Badge key={g} variant="secondary">{g}</Badge>)}</div>
        {!!preview.warnings.length && <ul className="list-disc space-y-1 rounded-lg bg-amber-500/10 py-2 pl-6 pr-3 text-xs leading-relaxed">{preview.warnings.map((w) => <li key={w}>{w}</li>)}</ul>}
        <details className="details"><summary>完整 YAML 预览</summary>
          <textarea readOnly aria-label="编译后的完整 YAML" rows={15} className="textarea mono my-2" value={preview.yaml} />
          <CopyButton value={preview.yaml} label="复制 YAML" /></details>
      </> : !previewError && <p className="muted" role="status">正在编译预览…</p>}
    </Section>
    {countriesOpen && <CountriesYamlDialog saved={saved} close={() => setCountriesOpen(false)} />}
    {link && <Modal title="订阅链接已生成" close={() => setLink("")}>
      <textarea aria-label="完整订阅 URL" readOnly className="textarea mono" rows={3} value={link} />
      <CopyButton value={link} label="复制订阅链接" /><p className="muted">在 Mihomo 客户端的订阅管理中添加此 URL 并更新。</p>
    </Modal>}
  </div>;
}

function RawEditor({ kind, saved, close }: { kind: "modules" | "profiles"; saved: Saved; close: () => void }) {
  const path = `/routing/${kind}/raw`;
  const [content, setContent] = useState<string>();
  const [error, setError] = useState("");
  useEffect(() => {
    const controller = new AbortController();
    api<{ content: string }>(path,"GET",undefined,controller.signal)
      .then((r) => { if (!controller.signal.aborted) setContent(r.content); })
      .catch((err) => { if (!controller.signal.aborted) setError(errorText(err)); });
    return () => controller.abort();
  }, [path]);
  return <Modal title={kind === "modules" ? "模块 YAML 源码编辑" : "模板 YAML 源码编辑"} wide close={close}
    submit={content === undefined ? undefined : "校验并保存"} action={async () => {
      await api(path, "PUT", { content }); await saved(); close();
    }}>
    {feedback(error)}<textarea aria-label="YAML 源码" className="textarea mono" rows={22} spellCheck={false}
      disabled={content === undefined} value={content ?? ""} onChange={(e) => setContent(e.target.value)} />
  </Modal>;
}

function ModuleEditor({ item, saved, close }: { item?: RoutingModule; saved: Saved; close: () => void }) {
  const lines = { fake_ip_filter: "fake-ip-filter", allow_rules: "启用时优先放行", rules: "模块规则", when_disabled_allow_rules: "停用时优先放行" } as const;
  return <Modal title={item ? "编辑规则模块" : "新增规则模块"} wide close={close} submit="保存模块" action={async (data) => {
    const str = (key: string) => String(data.get(key) ?? "").trim();
    const local = str("local_proxies");
    let proxies: unknown;
    try { proxies = JSON.parse(local || "[]"); } catch { throw new Error("本地出站须为有效的 JSON 数组。"); }
    await api("/routing/modules","POST",{ id: item?.id ?? "", name: str("name"), description: str("description"),
      stage: str("stage"), platform: str("platform"), default_enabled: data.has("default_enabled"),
      local_proxies: proxies, ...Object.fromEntries(Object.keys(lines).map((k) => [k,splitLines(str(k))])) });
    await saved(); close();
  }}>
    <Field label="模块名称"><Input required name="name" defaultValue={item?.name} maxLength={120} /></Field>
    <Field label="描述"><Input name="description" defaultValue={item?.description} /></Field>
    <div className="grid gap-3 sm:grid-cols-2"><Field label="规则阶段"><select className="select" name="stage" defaultValue={item?.stage ?? "stage3_block_patch"}>
      {Object.entries(stages).map(([id,name]) => <option key={id} value={id}>{name}</option>)}</select></Field>
      <Field label="适用平台"><select className="select" name="platform" defaultValue={item?.platform ?? "all"}>
        <option value="all">所有平台</option><option value="desktop_only">仅桌面</option></select></Field></div>
    <label className="flex items-center gap-2 text-sm"><input type="checkbox" name="default_enabled" defaultChecked={item?.default_enabled} />默认启用模块</label>
    {Object.entries(lines).map(([key,label]) => <Field key={key} label={label} hint="每行一条。"><textarea className="textarea mono"
      rows={key === "rules" ? 5 : 2} name={key} defaultValue={item?.[key as keyof typeof lines].join("\n")} /></Field>)}
    <Field label="本地出站 local_proxies" hint="填写 Mihomo direct 出站的 JSON 数组。"><textarea className="textarea mono" rows={4} name="local_proxies"
      defaultValue={JSON.stringify(item?.local_proxies ?? [], null, 2)} /></Field>
  </Modal>;
}

function ProfileEditor({ initial, modules, saved, close }: { initial: RoutingProfile; modules: RoutingModule[]; saved: Saved; close: () => void }) {
  const [p,setProfile] = useState(initial);
  const [rules,setRules] = useState(p.custom_rules.join("\n"));
  const patch = (change: Partial<RoutingProfile>) => setProfile((v) => ({...v,...change}));
  return <Modal title={p.id ? "编辑客户分流模板" : "新建客户分流模板"} wide close={close} submit="保存模板" action={async () => {
    await api("/routing/profiles","POST",{...p, name: p.name.trim(), custom_rules: splitLines(rules)}); await saved(); close();
  }}>
    <Field label="模板名称"><Input required maxLength={120} value={p.name} onChange={(e) => patch({name:e.target.value})} /></Field>
    <div className="grid gap-3 sm:grid-cols-2">
      <Field label="配置模式"><select className="select" value={p.mode} onChange={(e) => patch({mode:e.target.value as RoutingProfile["mode"]})}>
        <option value="Minimal">极简防漂移</option><option value="Complex">流媒体与地区分组</option></select></Field>
      <DeliverySelect value={p.delivery_mode} change={(delivery_mode) => patch({delivery_mode})} />
      <Field label="底表策略"><select className="select" value={p.base_routing} onChange={(e) => patch({base_routing:e.target.value as RoutingProfile["base_routing"]})}>
        <option value="Whitelist">国内直连，其余代理</option><option value="GfwOnly">仅命中代理名单时代理</option></select></Field>
      {p.mode === "Complex" && <Field label="地区组类型"><select className="select" value={p.region_group_type} onChange={(e) => patch({region_group_type:e.target.value as RoutingProfile["region_group_type"]})}>
        <option value="url-test">自动测速</option><option value="select">手动选择</option><option value="fallback">故障切换</option></select></Field>}
    </div>
    {p.mode === "Complex" && <fieldset className="space-y-2"><legend className="text-sm font-medium">专类业务组</legend>
      <div className="flex flex-wrap gap-2">{Object.entries(services).map(([id,name]) => <label key={id} className="flex items-center gap-1.5 rounded-md border border-border px-2 py-1 text-sm">
        <input type="checkbox" checked={p.enabled_services.includes(id)} onChange={() => patch({enabled_services:toggle(p.enabled_services,id)})} />{name}</label>)}</div></fieldset>}
    <fieldset className="space-y-2"><legend className="text-sm font-medium">规则与客户端配置</legend><Switches profile={p} change={patch} /></fieldset>
    <fieldset className="space-y-2"><legend className="text-sm font-medium">关联模块</legend>
      <ModuleChoices modules={modules} selected={p.enabled_module_ids} change={(enabled_module_ids) => patch({enabled_module_ids})} /></fieldset>
    <Field label="自定义规则"><textarea className="textarea mono" rows={4} value={rules} onChange={(e) => setRules(e.target.value)} /></Field>
  </Modal>;
}

function LibraryTab({ kind, catalog, reload }: { kind: "profiles" | "modules"; catalog: Catalog; reload: Saved }) {
  const [editor,setEditor] = useState<"raw" | { module?: RoutingModule } | { profile: RoutingProfile }>();
  const [error,setError] = useState("");
  const [pending,setPending] = useState(false);
  const isProfiles = kind === "profiles";
  const noun = isProfiles ? "模板" : "模块";
  const close = () => setEditor(undefined);
  async function mutate(path: string, method: string, confirmation: string) {
    if (!window.confirm(confirmation)) return;
    setPending(true); setError("");
    try { await api(`/routing/${kind}/${path}`, method, method === "POST" ? {} : undefined); await reload(); }
    catch (e) { setError(errorText(e)); } finally { setPending(false); }
  }
  return <Section title={isProfiles ? "客户分流模板" : "规则模块"} action={<div className="flex flex-wrap gap-2">
    <Button size="sm" variant="outline" onClick={() => setEditor("raw")}><FileCode2 />{isProfiles ? "模板 YAML 源码编辑" : "极客 YAML 源码编辑"}</Button>
    <Button size="sm" disabled={pending} variant="outline" onClick={() => void mutate("reset-presets","POST",`恢复内置${noun}的默认值？自建${noun}将保留。`)}><RefreshCw />恢复预设</Button>
    <Button size="sm" onClick={() => setEditor(isProfiles ? { profile: {...catalog.profiles[0], id:"", name:""} } : {})}><Plus />新增{noun}</Button></div>}>
    {feedback(error)}
    <div className="divide-y divide-border">{(isProfiles ? catalog.profiles : catalog.modules).map((item) => {
      const profile = "mode" in item ? item : undefined;
      return <div key={item.id} className="flex flex-wrap items-center justify-between gap-3 py-3">
        <div className="min-w-0"><p className="break-words text-sm font-medium">{item.name}</p>
          <p className="text-xs text-muted-foreground">{"stage" in item ? [stages[item.stage],item.platform === "desktop_only" ? "仅桌面" : "所有平台",`${ruleCount(item)} 条规则`].join(" · ")
            : [item.mode === "Minimal" ? "极简" : "复杂", item.delivery_mode === "HybridProviders" ? "混合托管" : "单文件",`${item.enabled_module_ids.length} 个模块`].join(" · ")}</p>
          {"description" in item && item.description && <p className="mt-1 text-xs">{item.description}</p>}</div>
        <div className="flex gap-1">
          <Button size="sm" variant="ghost" onClick={() => setEditor("mode" in item ? {profile:item} : {module:item})}><Pencil />编辑</Button>
          {profile && <Button size="sm" variant="ghost" onClick={() => setEditor({profile:{...profile,id:"",name:profile.name+" 副本"}})}><Copy />复制</Button>}
          {!(profile && ["preset-minimal","preset-complex"].includes(profile.id)) && <Button size="sm" variant="ghost" disabled={pending}
            onClick={() => void mutate(encodeURIComponent(item.id),"DELETE",`删除${noun}「${item.name}」？`)}><Trash2 />删除</Button>}
        </div></div>;
    })}</div>
    {editor === "raw" && <RawEditor kind={kind} saved={reload} close={close} />}
    {editor && typeof editor === "object" && ("profile" in editor
      ? <ProfileEditor initial={editor.profile} modules={catalog.modules} saved={reload} close={close} />
      : <ModuleEditor item={editor.module} saved={reload} close={close} />)}
  </Section>;
}

function SourceSettings({ initial, saved, close }: { initial: RoutingSources["settings"]; saved: Saved; close: () => void }) {
  const [settings, setSettings] = useState(initial);
  const [sources, setSources] = useState(initial.custom_sources.map((s,index) => ({ key:index, source:s })));
  const nextKey = useRef(sources.length);
  function patch(key: number, change: Partial<RoutingSource>) {
    setSources((old) => old.map((r) => r.key === key ? {...r,source:{...r.source,...change}} : r));
  }
  return <Modal title="同步策略与规则源" close={close} wide submit="保存设置" action={async () => {
    await api("/routing/sources/settings","PUT",{...settings,custom_sources:sources.map((r) => r.source)}); await saved(); close();
  }}>
    <label className="flex items-center gap-2 text-sm"><input type="checkbox" checked={settings.auto_sync}
      onChange={(e) => setSettings({...settings,auto_sync:e.target.checked})} />自动定期更新</label>
    <div className="grid gap-3 sm:grid-cols-2"><Field label="更新周期（小时）"><Input required type="number" min={1} max={168} value={settings.interval_hours || ""}
      onChange={(e) => setSettings({...settings,interval_hours:Number(e.target.value)})} /></Field>
      <Field label="上游镜像"><select className="select" value={settings.mirror}
        onChange={(e) => setSettings({...settings,mirror:e.target.value as typeof settings.mirror})}><option value="github">GitHub</option><option value="jsdelivr">jsDelivr</option></select></Field></div>
    <div className="flex items-center justify-between"><h3 className="font-medium">自定义 HTTPS 规则源</h3><Button size="sm" variant="outline" type="button"
      onClick={() => setSources([...sources,{key:nextKey.current++,source:{set_id:"",name:"",behavior:"classical",url:""}}])}><Plus />添加源</Button></div>
    {sources.map(({ key,source }) => <div key={key} className="grid gap-2 rounded-lg border border-border p-3 sm:grid-cols-2">
      <Field label="规则集 ID"><Input required pattern="[a-z0-9_-]{1,64}" value={source.set_id} onChange={(e) => patch(key,{set_id:e.target.value})} /></Field>
      <Field label="名称"><Input required value={source.name} onChange={(e) => patch(key,{name:e.target.value})} /></Field>
      <Field label="HTTPS 地址"><Input type="url" required value={source.url} onChange={(e) => patch(key,{url:e.target.value})} /></Field>
      <Field label="规则行为"><select className="select" value={source.behavior} onChange={(e) => patch(key,{behavior:e.target.value as RoutingSource["behavior"]})}>
        {["classical","domain","ipcidr"].map((b) => <option key={b}>{b}</option>)}</select></Field>
      <Button type="button" size="sm" variant="ghost" onClick={() => setSources(sources.filter((r) => r.key !== key))}><Trash2 />移除此源</Button>
    </div>)}
  </Modal>;
}

function SourceTab() {
  const [view,setView] = useState<RoutingSources>();
  const [settings,setSettings] = useState(false);
  const [busy,setBusy] = useState(false);
  const [error,setError] = useState("");
  const [syncError,setSyncError] = useState("");
  const read = useCallback(async (signal?: AbortSignal) => {
    const result = await api<RoutingSources>("/routing/sources","GET",undefined,signal);
    if (!signal?.aborted) { setView(result); setError(""); }
  }, []);
  useEffect(() => {
    const c = new AbortController();
    const refresh = () => { void read(c.signal).catch((e) => { if (!c.signal.aborted) setError(errorText(e)); }); };
    refresh();
    return () => c.abort();
  }, [read]);
  useEffect(() => {
    if (!view?.syncing || busy) return;
    const c = new AbortController();
    const timer = window.setInterval(() => { void read(c.signal).catch((e) => { if (!c.signal.aborted) setError(errorText(e)); }); }, 4000);
    return () => { c.abort(); clearInterval(timer); };
  }, [read, view?.syncing, busy]);
  async function sync(id?: string) {
    setBusy(true); setSyncError("");
    try {
      const r = await api<{success:boolean;error?:string}>("/routing/sync","POST",id ? {source_ids:[id]} : {});
      if (!r.success) setSyncError(r.error ?? "部分规则源同步失败，请查看各源状态。");
    } catch (e) { setSyncError(errorText(e)); }
    finally { try { await read(); } catch (e) { setError(errorText(e)); } setBusy(false); }
  }
  const groups = useMemo(() => {
    const groups = new Map<string,RoutingSources["sources"]>();
    for (const s of view?.sources ?? []) {
      const list = groups.get(s.category) ?? [];
      list.push(s); groups.set(s.category,list);
    }
    return [...groups];
  },[view]);
  return <div className="space-y-4">
    <Section title="规则同步" action={<div className="flex flex-wrap gap-2">
      <Button variant="outline" disabled={!view} onClick={() => setSettings(true)}><ListFilter />同步策略设置</Button>
      <Button disabled={busy || view?.syncing || !view} onClick={() => void sync()}><RefreshCw />{busy || view?.syncing ? "正在同步…" : "立即同步全部规则"}</Button></div>}>
      {view && <dl className="grid gap-4 text-sm sm:grid-cols-3">
        <div><dt className="muted">上次同步</dt><dd>{view.last_sync_at ? stamp(view.last_sync_at) : "尚未同步"}</dd></div>
        <div><dt className="muted">活动快照 ID</dt><dd className="break-all font-mono">{view.active_snapshot_id ?? "尚无活动快照"}</dd></div>
        <div><dt className="muted">更新策略</dt><dd>{view.settings.auto_sync ? `每 ${view.settings.interval_hours} 小时` : "手动更新"} · {view.settings.mirror === "github" ? "GitHub" : "jsDelivr"}</dd></div>
      </dl>}
      {feedback(error)}{feedback(syncError)}
    </Section>
    {groups.map(([category, sources]) => <details key={category} className={box} open={category === "VPSDance/ai-proxy-rules" || sources.some((s) => s.last_error)}>
      <summary className="cursor-pointer font-medium">{category === "MetaCubeX/meta-rules-dat" ? "MetaCubeX 流媒体扩展" : category === "custom" ? "自定义源" : category} · {sources.length}</summary>
      <div className="divide-y divide-border">{sources.map((s) => <div key={s.set_id} className="flex flex-wrap items-center justify-between gap-2 py-2.5">
        <div className="min-w-0"><p className="break-words text-sm font-medium">{s.name} <code className="text-xs text-muted-foreground">{s.set_id}</code></p>
          <p className="text-xs text-muted-foreground">{s.last_error ? "同步失败" : s.sha256 ? "已同步" : "待同步"} · {s.count} 条 · {s.updated_at ? stamp(s.updated_at) : "尚无更新时间"}</p>
          {s.last_error && <p className="break-words text-xs text-destructive">{s.last_error}</p>}</div>
        <Button size="sm" variant="ghost" disabled={busy || view?.syncing} onClick={() => void sync(s.set_id)}><RefreshCw />单源重试</Button></div>)}</div>
    </details>)}
    {settings && view && <SourceSettings initial={view.settings} saved={read} close={() => setSettings(false)} />}
  </div>;
}

export function ClientRouting({ state, saved }: { state: PanelState; saved: Saved }) {
  const [tab,setTab] = useState<typeof tabs[number][0]>("wizard");
  const [catalog,setCatalog] = useState<Catalog>();
  const [error,setError] = useState("");
  const read = useCallback(async (signal?: AbortSignal) => {
    const [profiles, modules] = await Promise.all([
      loadRoutingProfiles(signal), api<RoutingModule[]>("/routing/modules","GET",undefined,signal),
    ]);
    if (!signal?.aborted) { setCatalog({profiles,modules}); setError(""); }
  },[]);
  useEffect(() => {
    const c = new AbortController();
    void read(c.signal).catch((e) => { if (!c.signal.aborted) setError(errorText(e)); });
    return () => c.abort();
  },[read]);
  return <div className="space-y-4">
    <nav aria-label="分流订阅工作台" className="flex flex-wrap gap-1 rounded-lg border border-border bg-muted/40 p-1">
      {tabs.map(([id,label,Icon]) => <Button key={id} size="sm" variant={tab === id ? "secondary" : "ghost"} aria-current={tab === id ? "page" : undefined}
        onClick={() => setTab(id)}><Icon />{label}</Button>)}</nav>
    {tab === "sources" ? <SourceTab /> : <>
      {feedback(error)}
      {catalog ? (tab === "wizard" ? <Wizard state={state} saved={saved} catalog={catalog} reload={read} />
        : <LibraryTab key={tab} kind={tab} catalog={catalog} reload={read} />)
        : !error && <p className="muted">正在读取模板与模块…</p>}
    </>}
  </div>;
}
