import { useEffect, useState } from "react";
import { Check, FileCode2, Pencil, RotateCcw, Search } from "lucide-react";
import { api } from "../api";
import type { CountryTag } from "../types";
import { CopyButton, Modal, errorText } from "./shared";
import { Button } from "./ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "./ui/dialog";
import { Input } from "./ui/input";
import { Popover, PopoverContent, PopoverTrigger } from "./ui/popover";

function flag(code: string) {
  return String.fromCodePoint(...Array.from(code, (letter) => 0x1f1e6 + letter.charCodeAt(0) - 65));
}

export const COMMON_COUNTRIES = [
  ["HK", "香港", "hong kong hongkong xianggang hkg"],
  ["JP", "日本", "japan riben tokyo"],
  ["SG", "新加坡", "singapore xinjiapo"],
  ["US", "美国", "united states america usa meiguo"],
  ["TW", "台湾", "taiwan taipei"],
  ["GB", "英国", "united kingdom uk britain yingguo"],
  ["DE", "德国", "germany deguo"],
  ["FR", "法国", "france faguo"],
  ["KR", "韩国", "south korea hanguo"],
  ["NL", "荷兰", "netherlands helan"],
  ["CA", "加拿大", "canada jianada"],
  ["AU", "澳大利亚", "australia aodaliya aozhou"],
  ["MO", "澳门", "macau macao aomen"],
  ["CN", "中国", "china zhongguo"],
  ["RU", "俄罗斯", "russia eluosi"],
  ["IN", "印度", "india yindu"],
  ["TR", "土耳其", "turkey tuerqi"],
  ["MY", "马来西亚", "malaysia malaixiya"],
  ["TH", "泰国", "thailand taiguo"],
  ["VN", "越南", "vietnam yuenan"],
  ["PH", "菲律宾", "philippines feilvbin"],
  ["ID", "印尼", "indonesia yinni"],
  ["AR", "阿根廷", "argentina agenting"],
  ["BR", "巴西", "brazil baxi"],
  ["IT", "意大利", "italy yidali"],
  ["ES", "西班牙", "spain xibanya"],
  ["CH", "瑞士", "switzerland ruishi"],
  ["SE", "瑞典", "sweden ruidian"],
  ["FI", "芬兰", "finland fenlan"],
  ["PL", "波兰", "poland bolan"],
  ["AE", "阿联酋", "united arab emirates dubai alianqiu"],
  ["ZA", "南非", "south africa nanfei"],
  ["MX", "墨西哥", "mexico moxige"],
  ["CL", "智利", "chile zhili"],
  ["NG", "尼日利亚", "nigeria niriliya"],
  ["PK", "巴基斯坦", "pakistan bajisitan"],
  ["EG", "埃及", "egypt aiji"],
  ["IL", "以色列", "israel yiselie"],
  ["UA", "乌克兰", "ukraine wukelan"],
].map(([code, name, keywords]) => ({ code, name, flag: flag(code), keywords }));

const sourceNames = { manual: "手动指定", geoip: "离线 IP 识别", name: "名称或域名识别", unknown: "未识别" };
const countriesPath = "/routing/countries";
type Saved = () => Promise<void>;

function CountryChoices({ targets, current, restore, saved, close, openYaml }: {
  targets: string[]; current?: string | null; restore: boolean; saved: Saved;
  close: () => void; openYaml?: () => void;
}) {
  const [search, setSearch] = useState("");
  const [pending, setPending] = useState(false);
  const [error, setError] = useState("");
  const query = search.trim().toLowerCase();
  const matches = COMMON_COUNTRIES.filter(({ code, name, keywords }) =>
    code.toLowerCase().includes(query) || name.includes(query) || keywords.includes(query));
  const code = query === "uk" ? "GB" : query.toUpperCase();
  const custom = /^[a-z]{2}$/.test(query) && !COMMON_COUNTRIES.some((country) => country.code === code);

  async function apply(country: string | null) {
    setPending(true);
    setError("");
    try {
      await api(countriesPath, "POST", { targets, country });
      await saved();
      close();
    } catch (err) {
      setError(errorText(err));
    } finally {
      setPending(false);
    }
  }

  return <fieldset disabled={pending} className="min-w-0 space-y-3" aria-busy={pending}>
    <div className="relative">
      <Search aria-hidden className="pointer-events-none absolute left-2.5 top-1/2 size-3.5 -translate-y-1/2 text-muted-foreground" />
      <Input className="pl-8" aria-label="搜索国家或地区" placeholder="代码、中文、英文或拼音"
        value={search} onChange={(event) => setSearch(event.target.value)} />
    </div>
    <div className="grid max-h-56 grid-cols-2 gap-1 overflow-y-auto">
      {custom && <Button type="button" size="sm" variant="outline" className="col-span-2 justify-start"
        onClick={() => void apply(code)}>{flag(code)} 使用 {code}</Button>}
      {matches.map((country) => <Button key={country.code} type="button" size="sm"
        variant={current === country.code ? "secondary" : "ghost"} className="justify-start gap-1.5"
        aria-pressed={current === country.code} onClick={() => void apply(country.code)}>
        <span aria-hidden>{country.flag}</span> {country.name}
        {current === country.code && <Check className="ml-auto size-3" />}
      </Button>)}
      {!custom && matches.length === 0 && <p className="col-span-2 py-2 text-sm text-muted-foreground">没有匹配的地区，可输入二位代码。</p>}
    </div>
    {error && <p role="alert" className="break-words text-sm text-destructive">{error}</p>}
    {(restore || openYaml) && <div className="flex flex-wrap gap-1 border-t border-border pt-2">
      {restore && <Button type="button" size="sm" variant="ghost" onClick={() => void apply(null)}>
        <RotateCcw />恢复自动识别
      </Button>}
      {openYaml && <Button type="button" size="sm" variant="ghost" onClick={openYaml}>
        <FileCode2 />YAML 源码配置
      </Button>}
    </div>}
  </fieldset>;
}

export function CountryBadgePicker({ target, country, saved, readOnly = false, openYaml }: {
  target: string; country?: CountryTag; saved: Saved; readOnly?: boolean; openYaml: () => void;
}) {
  const [open, setOpen] = useState(false);
  const manual = country?.source === "manual";
  const name = country?.code ? country.name : "未识别";
  const title = `${name} · ${sourceNames[country?.source ?? "unknown"]}`;
  const style = `inline-flex shrink-0 items-center gap-1 rounded-full border px-2 py-0.5 text-xs font-medium ${manual
    ? "border-primary/40 bg-primary/5 text-primary" : "border-border bg-muted/40 text-muted-foreground"}`;
  const label = <><span aria-hidden>{country?.flag ?? "🌐"}</span>{name}{manual && <Pencil className="size-2.5" />}</>;
  if (readOnly) return <span className={style} title={title}>{label}</span>;
  return <Popover open={open} onOpenChange={setOpen}>
    <PopoverTrigger asChild>
      <button type="button" className={`${style} cursor-pointer hover:border-primary focus-visible:outline-primary`}
        aria-label={`设置出口地区，当前${title}`} title={title}>{label}</button>
    </PopoverTrigger>
    <PopoverContent align="start" collisionPadding={8} className="w-72 max-w-[calc(100vw-1rem)] p-3">
      <CountryChoices targets={[target]} current={country?.code} restore={manual} saved={saved}
        close={() => setOpen(false)} openYaml={() => { setOpen(false); openYaml(); }} />
    </PopoverContent>
  </Popover>;
}

export function BatchCountryDialog({ targets, title, saved, close }: {
  targets: string[]; title: string; saved: Saved; close: () => void;
}) {
  return <Modal title={title} description={`选择后立即更新已选的 ${targets.length} 项。`} close={close}>
    <CountryChoices targets={targets} restore saved={saved} close={close} />
  </Modal>;
}

interface RawCountries { path: string; content: string; etag: string; error: string | null }

export function CountriesYamlDialog({ saved, close }: { saved: Saved; close: () => void }) {
  const [disk, setDisk] = useState<RawCountries>();
  const [content, setContent] = useState("");
  const [pending, setPending] = useState<"read" | "save" | null>("read");
  const [error, setError] = useState("");
  const dirty = !!disk && content !== disk.content;
  const discard = () => !dirty || window.confirm("放弃尚未保存的 YAML 修改？");

  async function read(signal?: AbortSignal) {
    setPending("read");
    setError("");
    try {
      const raw = await api<RawCountries>(countriesPath + "/raw", "GET", undefined, signal);
      if (!signal?.aborted) { setDisk(raw); setContent(raw.content); }
    } catch (err) {
      if (!signal?.aborted) setError(errorText(err));
    } finally {
      if (!signal?.aborted) setPending(null);
    }
  }

  useEffect(() => {
    const controller = new AbortController();
    void read(controller.signal);
    return () => controller.abort();
  }, []);

  async function save() {
    if (!disk) return;
    setPending("save");
    setError("");
    try {
      const { etag } = await api<{ etag: string }>(countriesPath + "/raw", "PUT", { content, expected_etag: disk.etag });
      setDisk({ ...disk, content, etag, error: null });
      await saved();
      close();
    } catch (err) {
      setError(errorText(err));
    } finally {
      setPending(null);
    }
  }

  return <Dialog open onOpenChange={(open) => { if (!open && pending !== "save" && discard()) close(); }}>
    <DialogContent className="max-h-[92dvh] w-[calc(100%-1.5rem)] max-w-3xl gap-3 overflow-y-auto rounded-xl">
      <DialogHeader className="mb-0">
        <DialogTitle>出口地区 YAML 配置</DialogTitle>
        <DialogDescription>手动覆盖和自定义关键词保存在同一份服务器文件中。</DialogDescription>
      </DialogHeader>
      {disk && <div className="flex flex-wrap items-center gap-2">
        <code className="break-all text-xs text-muted-foreground">{disk.path}</code>
        <CopyButton size="sm" value={disk.path} label="复制路径" />
      </div>}
      {disk?.error && <p role="alert" className="break-words rounded-md bg-amber-500/10 p-2 text-sm text-amber-800 dark:text-amber-300">{disk.error}</p>}
      <textarea aria-label="countries.yaml 源码" className="textarea mono min-h-48 font-mono text-sm"
        rows={14} spellCheck={false} disabled={!disk || !!pending} value={content} onChange={(e) => setContent(e.target.value)} />
      {error && <p role="alert" className="break-words text-sm text-destructive">{error}</p>}
      <DialogFooter className="gap-y-2 pt-1">
        <Button type="button" variant="outline" disabled={!!pending} onClick={() => { if (discard()) void read(); }}>
          <RotateCcw />{pending === "read" ? "正在读取…" : "重新读取磁盘"}
        </Button>
        <Button type="button" disabled={!disk || !!pending} onClick={() => void save()}>
          {pending === "save" ? "正在保存…" : "保存配置"}
        </Button>
      </DialogFooter>
    </DialogContent>
  </Dialog>;
}
