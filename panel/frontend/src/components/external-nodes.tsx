import { useState } from "react";
import { FolderKanban, Globe, MoreHorizontal, Pencil, Plus, Search, Trash2 } from "lucide-react";
import { api } from "../api";
import { parseExternalSummary } from "../lib/business";
import type { PanelState, External } from "../types";
import { AutoGroups, ManualGroup, BatchImport } from "./sharing";
import { AccessDialog } from "./access-dialog";
import { BatchCountryDialog, CountriesYamlDialog, CountryBadgePicker } from "./country-picker";
import { Field, Modal, Empty, field, download, errorText } from "./shared";
import { Badge } from "./ui/badge";
import { Button } from "./ui/button";
import { Card, CardHeader, CardHeading, CardTable, CardTitle, CardToolbar } from "./ui/card";
import { Input } from "./ui/input";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "./ui/dropdown-menu";

type ExternalDialog =
  | { kind: "importBatch" | "auto" | "countriesYaml" }
  | { kind: "share" | "edit" | "group" | "delete"; id: string }
  | { kind: "subscription" | "export" | "removeBatch" | "countries"; ids: string[] };

export function ExternalNodes({ state, saved, apply, createLine, importExternal }: {
  state: PanelState; saved: () => Promise<void>; apply: () => Promise<void>;
  createLine: (id: string) => void; importExternal: () => void;
}) {
  const [externalSearch, setExternalSearch] = useState("");
  const [selected, setSelected] = useState<string[]>([]);
  const [modal, setModal] = useState<ExternalDialog | null>(null);
  const close = () => setModal(null);
  const editCountries = (state.viewer?.role ?? "admin") === "admin" && !new URLSearchParams(location.search).get("remote");
  const openYaml = () => setModal({ kind: "countriesYaml" });
  const chosen = state.externals.filter((e) => selected.includes(e.id));
  const externalQuery = externalSearch.trim().toLowerCase();
  const filteredExternals = state.externals
    .map(external => ({ external, ...parseExternalSummary(external.url) }))
    .filter(({ external, protocol, target }) =>
      `${external.name} ${protocol} ${target}`.toLowerCase().includes(externalQuery),
    );

  function renderDialog() {
    if (!modal) return null;
    const e = "id" in modal ? state.externals.find((e) => e.id === modal.id) : undefined;
    switch (modal.kind) {
    case "countriesYaml":
      return <CountriesYamlDialog saved={saved} close={close} />;
    case "countries":
      return <BatchCountryDialog title="批量设置外部节点地区" targets={modal.ids.map((id) => `external:${id}`)} saved={saved} close={close} />;
    case "importBatch":
      return (
        <BatchImport state={state} close={close} saved={saved} />
      );
    case "auto":
      return (
        <AutoGroups state={state} close={close} saved={saved} />
      );
    case "share":
      return e && (
        <AccessDialog
          external={e}
          state={state}
          saved={saved}
          close={close}
        />
      );
    case "group":
      return e && (
        <ManualGroup
          external={e}
          state={state}
          close={close}
          saved={saved}
        />
      );
    case "edit":
      return e && (
        <Modal
          title="编辑外部代理"
          description="保存后将预览并同步受影响的链式代理。"
          submit="保存"
          close={close}
          action={async (data) => {
            await api(`/externals/${e.id}`, "POST", {
              name: field(data, "name"),
              url: field(data, "url"),
            });
            await saved();
            close();
            await apply();
          }}
        >
          <Field label="名称">
            <Input
              name="name"
              defaultValue={e.name}
              required
            />
          </Field>
          <Field label="分享链接或单节点配置">
            <textarea
              className="textarea mono"
              name="url"
              rows={6}
              defaultValue={e.url}
              required
            />
          </Field>
        </Modal>
      );
    case "delete":
      return e && (
        <Modal
          title="删除外部代理"
          description={`确定移除「${e.name}」吗？`}
          submit="删除"
          close={close}
          action={async () => {
            await api(
              `/externals/${e.id}`,
              "DELETE",
            );
            await saved();
            close();
          }}
        />
      );
    case "subscription":
      return <AccessDialog selectedExternals={modal.ids} state={state} saved={saved} close={close} />;
    case "export":
    case "removeBatch":
      return <ExternalBatch ids={modal.ids} externals={state.externals} deleting={modal.kind === "removeBatch"}
        saved={saved} close={close} />;
    }
  }

  return (
    <>
      <Card>
        <CardHeader className="gap-3">
          <CardHeading className="flex items-center gap-2 space-y-0">
            <CardTitle>已导入落地节点</CardTitle>
            <Badge variant="secondary" appearance="light" size="sm">
              {filteredExternals.length} / {state.externals.length}
            </Badge>
          </CardHeading>
          <CardToolbar className="flex-wrap">
            {editCountries && <Button size="sm" variant="outline" onClick={openYaml}>地区源码 (YAML)</Button>}
            {chosen.length > 0 && (
              <>
                {editCountries && <Button variant="outline" onClick={() => setModal({ kind: "countries", ids: chosen.map((e) => e.id) })}>设置地区</Button>}
                <Button variant="outline" onClick={() => setModal({ kind: "subscription", ids: chosen.map((e) => e.id) })}>创建订阅</Button>
                <Button variant="outline" onClick={() => setModal({ kind: "export", ids: chosen.map((e) => e.id) })}>批量导出</Button>
                <Button variant="outline" onClick={() => setModal({ kind: "removeBatch", ids: chosen.map((e) => e.id) })}>批量删除</Button>
              </>
            )}
            {state.externals.length > 0 && (
              <div className="relative w-full sm:w-56">
                <Search className="pointer-events-none absolute left-3 top-1/2 size-3.5 -translate-y-1/2 text-muted-foreground" />
                <Input
                  className="pl-8.5"
                  aria-label="搜索外部代理"
                  placeholder="搜索节点名称或地址"
                  value={externalSearch}
                  onChange={(event) => { setExternalSearch(event.target.value); setSelected([]); }}
                />
              </div>
            )}
            <Button
              variant="outline"
              onClick={() =>
                setModal({ kind: "importBatch" })
              }
            >
              批量导入
            </Button>
            <Button
              variant="outline"
              onClick={() =>
                setModal({ kind: "auto" })
              }
            >
              自动分组
            </Button>
            <Button onClick={() => importExternal()}>
              <Plus />
              导入外部代理
            </Button>
          </CardToolbar>
        </CardHeader>

        {filteredExternals.length ? (
          <CardTable>
            <div className="overflow-x-auto fleet-responsive" role="region" aria-label="外部代理表">
              <table className="data-table">
                <thead>
                  <tr>
                    <th className="w-10">
                      <input type="checkbox" aria-label="选择全部外部代理"
                        checked={filteredExternals.every(({ external }) => selected.includes(external.id))}
                        onChange={(e) => setSelected(e.target.checked ? filteredExternals.map(({ external }) => external.id) : [])} />
                    </th>
                    <th>节点名称</th>
                    <th>协议 / 地址</th>
                    <th>资源分组</th>
                    <th className="text-right">操作</th>
                  </tr>
                </thead>
                <tbody>
                  {filteredExternals.map(({ external: e, protocol, target }) => {
                    const groupName = state.resources?.find((r) =>
                      r.members.includes(`external:${e.id}`),
                    )?.name;
                    return (
                      <tr key={e.id}>
                        <td data-label="选择">
                          <input type="checkbox" aria-label={`选择 ${e.name}`} checked={selected.includes(e.id)}
                            onChange={(event) => setSelected((old) => event.target.checked ? [...old, e.id] : old.filter((id) => id !== e.id))} />
                        </td>
                        <td data-label="节点名称">
                          <div className="flex flex-wrap items-center gap-1.5">
                            <p className="break-all font-semibold text-foreground">{e.name}</p>
                            <CountryBadgePicker target={`external:${e.id}`} country={e.country}
                              saved={saved} readOnly={!editCountries} openYaml={openYaml} />
                          </div>
                        </td>
                        <td data-label="协议 / 地址">
                          <div className="flex flex-wrap items-center gap-2">
                            <Badge variant="primary" appearance="light" size="sm">
                              {protocol}
                            </Badge>
                            <span className="mono break-all text-xs text-muted-foreground">
                              {target}
                            </span>
                          </div>
                        </td>
                        <td data-label="资源分组">
                          {groupName ? (
                            <Badge variant="info" appearance="light" size="sm">
                              {groupName}
                            </Badge>
                          ) : (
                            <span className="text-xs text-muted-foreground">
                              未分组
                            </span>
                          )}
                        </td>
                        <td data-label="操作">
                          <div className="flex flex-wrap items-center justify-start gap-1.5 md:justify-end">
                            <Button
                              size="sm"
                              variant="outline"
                              onClick={() =>
                                setModal({ kind: "share", id: e.id })
                              }
                            >
                              链接 / Mihomo
                            </Button>
                            <Button
                              size="sm"
                              variant="outline"
                              onClick={() =>
                                createLine(e.id)
                              }
                            >
                              用于新建代理
                            </Button>
                            <DropdownMenu>
                              <DropdownMenuTrigger asChild>
                                <Button
                                  variant="ghost"
                                  size="sm"
                                  mode="icon"
                                  aria-label={`${e.name} 更多操作`}
                                >
                                  <MoreHorizontal className="size-4" />
                                </Button>
                              </DropdownMenuTrigger>
                              <DropdownMenuContent
                                align="end"
                                collisionPadding={8}
                                className="min-w-50"
                              >
                                <DropdownMenuItem
                                  onSelect={() =>
                                    setModal({ kind: "group", id: e.id })
                                  }
                                >
                                  <FolderKanban />
                                  设置资源组
                                </DropdownMenuItem>
                                <DropdownMenuItem
                                  onSelect={() =>
                                    setModal({ kind: "edit", id: e.id })
                                  }
                                >
                                  <Pencil />
                                  编辑配置
                                </DropdownMenuItem>
                                <DropdownMenuSeparator />
                                <DropdownMenuItem
                                  variant="destructive"
                                  onSelect={() =>
                                    setModal({ kind: "delete", id: e.id })
                                  }
                                >
                                  <Trash2 />
                                  删除节点
                                </DropdownMenuItem>
                              </DropdownMenuContent>
                            </DropdownMenu>
                          </div>
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          </CardTable>
        ) : (
          <Empty
            icon={Globe}
            title={state.externals.length ? "没有匹配的外部代理" : "尚未导入外部代理"}
            action={
              !state.externals.length && (
                <Button onClick={() => importExternal()}>
                  <Plus />
                  导入外部代理
                </Button>
              )
            }
          >
            导入第三方节点链接或 Mihomo 配置，即可作为链式代理的出口落地。
          </Empty>
        )}
      </Card>
      {renderDialog()}
    </>
  );
}

function ExternalBatch({ ids, externals, deleting, saved, close }: {
  ids: string[]; externals: External[]; deleting: boolean; saved: () => Promise<void>; close: () => void;
}) {
  const [result, setResult] = useState<{ done: number; errors: string[] }>();
  const targets = externals.filter((e) => ids.includes(e.id));
  return <Modal title={`${deleting ? "批量删除" : "批量导出"}外部代理 · ${ids.length} 条`}
    close={close} submit={result ? undefined : deleting ? "确认删除" : "下载链接"}
    action={async () => {
      const links: string[] = [], errors: string[] = [];
      for (const e of targets) {
        try {
          const path = `/externals/${encodeURIComponent(e.id)}`;
          if (deleting) await api(path, "DELETE");
          else links.push((await api<{ share: string }>(path + "/export")).share);
        } catch (err) { errors.push(`${e.name}：${errorText(err)}`); }
      }
      if (links.length) download("external-links.txt", links.join("\n"));
      setResult({ done: targets.length - errors.length, errors });
      if (deleting) await saved();
    }}>
    {result ? <>
      <p role="status">已{deleting ? "删除" : "导出"} {result.done} 条</p>
      {result.errors.length > 0 && <p role="alert" className="whitespace-pre-line text-destructive">{result.errors.join("\n")}</p>}
    </> : <p className="muted">{targets.map((e) => e.name).join("、")}</p>}
  </Modal>;
}
