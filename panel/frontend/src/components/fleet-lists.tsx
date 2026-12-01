import { Network } from "lucide-react";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import { Card, CardHeader, CardHeading, CardTitle } from "./ui/card";
import { Pagination, InfoTip } from "./shared";
import { PAGE_SIZE } from "./fleet-state";
import type { FleetView } from "./use-fleet";
import { FleetVpsList } from "./fleet-vps";
import { FleetLineList, FleetExternals } from "./fleet-lines";

export function FleetLists({ view }: { view: FleetView }) {
  const {
    tab, total, search, setSearch, setPage, sort, setSort, host, navigate, setHost, remotes, filter,
    setFilter, busy, run, openLine, openExternal, externals, currentPage,
  } = view;
  return (
    <Card className="fleet-list-card">
      <CardHeader>
        <CardHeading className="flex items-center gap-2 space-y-0">
          <CardTitle>
            {tab === "vps"
              ? "VPS 列表"
              : tab === "lines"
                ? "所有代理"
                : "外部代理"}
          </CardTitle>
          {tab === "lines" && <InfoTip>代理速率反映实时业务吞吐，非带宽测速；空闲时速率较低属正常现象。</InfoTip>}
          {tab === "externals" && <InfoTip>外部代理作为链式出网节点使用，不单独采集网卡速率；先筛选指定 VPS 即可为其导入。</InfoTip>}
        </CardHeading>
        <span className="fleet-record-count">{total} 条记录</span>
      </CardHeader>

      <div
        className={
          tab === "vps"
            ? "fleet-filterbar fleet-filterbar-vps"
            : "fleet-filterbar"
        }
        aria-label={tab === "vps" ? "搜索与筛选 VPS" : undefined}
      >
        <Input
          className={tab === "vps" ? "w-full" : "sm:max-w-72"}
          aria-label="搜索总控列表"
          placeholder={
            tab === "vps"
              ? "搜索 VPS 名称或地址"
              : "搜索 VPS、地址或代理名称"
          }
          value={search}
          onChange={(e) => {
            setSearch(e.target.value);
            setPage(1);
          }}
        />
        {tab !== "externals" && (
          <select
            aria-label="列表排序"
            className={
              tab === "vps" ? "select w-full sm:w-auto" : "select w-auto"
            }
            value={sort}
            onChange={(e) => {
              setSort(e.target.value);
              setPage(1);
            }}
          >
            <option value="default">默认顺序</option>
            <option value="attention">异常优先</option>
            <option value="rate">当前吞吐从高到低</option>
          </select>
        )}
        {host && tab !== "vps" && (
          <Button size="sm" variant="ghost" onClick={() => navigate("vps")}>
            返回 VPS 列表
          </Button>
        )}
        {tab !== "vps" && (
          <select
            className="select w-auto max-w-full"
            aria-label="筛选 VPS"
            value={host}
            onChange={(e) => {
              setHost(e.target.value);
              setPage(1);
            }}
          >
            <option value="">所有 VPS</option>
            {remotes.map((r) => (
              <option key={r.id} value={r.id}>
                {r.name}
              </option>
            ))}
          </select>
        )}
        {tab !== "externals" && (
          <select
            className={
              tab === "vps" ? "select w-full sm:w-auto" : "select w-auto"
            }
            aria-label="筛选总控状态"
            value={filter}
            onChange={(e) => {
              setFilter(e.target.value);
              setPage(1);
            }}
          >
            <option value="">所有状态</option>
            <option value="attention">需要关注</option>
            {tab === "vps" ? (
              <>
                <option value="offline">失联 / 过期</option>
                <option value="mismatch">版本不一致</option>
              </>
            ) : (
              <>
                <option value="enabled">已启用</option>
                <option value="disabled">已停用</option>
              </>
            )}
          </select>
        )}
        {(search || host || filter) && (
          <Button
            size="sm"
            variant="ghost"
            onClick={() => {
              setSearch("");
              setHost("");
              setFilter("");
              setPage(1);
            }}
          >
            清除筛选
          </Button>
        )}
        {host && tab === "lines" && (
          <Button
            size="sm"
            disabled={busy}
            onClick={() =>
              void run(() => openLine(remotes.find((r) => r.id === host)!))
            }
          >
            新建代理
          </Button>
        )}
        {host && tab === "externals" && (
          <Button
            size="sm"
            disabled={busy}
            onClick={() =>
              void run(() =>
                openExternal(remotes.find((r) => r.id === host)!),
              )
            }
          >
            导入外部代理
          </Button>
        )}
      </div>

      {tab === "vps" && <FleetVpsList view={view} />}

      {tab === "lines" && <FleetLineList view={view} />}

      {tab === "externals" && <FleetExternals view={view} />}

      {!total && (
        <div className="fleet-empty">
          <Network aria-hidden="true" />
          <p>没有符合条件的记录</p>
          <span>调整搜索或筛选条件后重试。</span>
        </div>
      )}

      <Pagination pageSize={PAGE_SIZE} showPageSize total={total} page={currentPage} change={setPage} />
    </Card>
  );
}
