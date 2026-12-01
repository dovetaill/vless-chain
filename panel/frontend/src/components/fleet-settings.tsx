import { Server, ShieldCheck } from "lucide-react";
import { api } from "../api";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import { Card, CardContent, CardHeader, CardHeading, CardTitle } from "./ui/card";
import { Field, CopyButton, InfoTip } from "./shared";
import { PolicyFields } from "./management";
import type { FleetView } from "./use-fleet";


export function FleetSettings({ view }: { view: FleetView }) {
  const {
    data, busy, run, refresh, setInvite, invite, setMessage, override, policy, setOverride,
    setPolicy,
  } = view;
  return (
    <div className="fleet-settings">
      <Card className="fleet-access-settings">
        <CardHeader>
          <CardHeading className="flex items-center gap-1.5 space-y-0">
            <CardTitle>接入与授权</CardTitle>
            <InfoTip>
              每台 VPS 仍保留本地独立面板；接入后总控可统一编排代理、执行批量升级与免密跳转。
            </InfoTip>
          </CardHeading>
        </CardHeader>
        <CardContent className="space-y-4">
          <section className="fleet-setting-section">
            <h4>
              <ShieldCheck aria-hidden="true" />
              允许上级总控纳管本机
            </h4>
            {data?.controller ? (
              <div className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border bg-card px-3.5 py-2.5 text-xs">
                <span>
                  已授权总控：<strong className="mono">{data.controller}</strong>
                </span>
                <Button
                  size="sm"
                  variant="outline"
                  disabled={busy}
                  onClick={() => {
                    if (window.confirm("解除总控授权并恢复本地监控策略？"))
                      void run(async () => {
                        await api("/fleet/unbind", "POST", {});
                        await refresh();
                      });
                  }}
                >
                  解除授权
                </Button>
              </div>
            ) : (
              <div>
                <Button
                  variant="outline"
                  disabled={busy}
                  onClick={() =>
                    void run(async () => {
                      const result = await api<{ code: string }>(
                        "/fleet/invite",
                        "POST",
                        {},
                      );
                      setInvite(result.code);
                    })
                  }
                >
                  生成本机接入码（10 分钟有效）
                </Button>
              </div>
            )}
            {invite && (
              <div className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-dashed border-input bg-card p-3">
                <code className="mono break-all text-xs">{invite}</code>
                <CopyButton size="sm" value={invite} />
              </div>
            )}
          </section>

          <section className="fleet-setting-section">
            <h4>
              <Server aria-hidden="true" />
              接入远端 VPS
            </h4>
            <p className="text-xs leading-relaxed text-muted-foreground">
              先在目标 VPS 的「多机总控 → 总控设置」生成一次性接入码，再回到本页填写。
            </p>
            <form
              className="grid items-end gap-3.5 md:grid-cols-2"
              onSubmit={(e) => {
                e.preventDefault();
                const form = e.currentTarget,
                  values = new FormData(form);
                void run(async () => {
                  await api(
                    "/fleet/connect",
                    "POST",
                    Object.fromEntries(values),
                  );
                  form.reset();
                  await refresh();
                  setMessage("VPS 已接入。");
                });
              }}
            >
              <Field label="VPS 名称">
                <Input
                  name="name"
                  required
                  maxLength={120}
                  placeholder="例如：东京 CN2-01"
                />
              </Field>
              <Field label="远端面板 HTTPS 地址">
                <Input
                  name="url"
                  type="url"
                  required
                  placeholder="https://panel.example.com"
                />
              </Field>
              <div className="md:col-span-2">
                <Field label="远端一次性接入码">
                  <Input
                    name="code"
                    type="password"
                    required
                    autoComplete="off"
                    placeholder="粘贴目标 VPS 生成的 10 分钟有效接入码"
                  />
                </Field>
              </div>
              <div className="md:col-span-2">
                <Button disabled={busy}>接入面板</Button>
              </div>
            </form>
          </section>
        </CardContent>
      </Card>

      <Card className="fleet-policy-settings">
        <CardHeader>
          <CardHeading className="flex items-center gap-1.5 space-y-0">
            <CardTitle>统一监控策略</CardTitle>
            <InfoTip>
              启用后将统一覆盖所有已接入 VPS 的探测周期与阈值，但不会删除各机器原有的本地策略；关闭覆盖后自动恢复。通知渠道在本机「监控告警」中配置。
            </InfoTip>
          </CardHeading>
        </CardHeader>
        <CardContent><form className="space-y-4" onSubmit={(e) => {
          e.preventDefault();
          void run(async () => {
            await api("/fleet/policy", "POST", override ? policy : null);
            await refresh();
            setMessage("总控策略已保存。");
          });
        }}>
          <label className="flex items-center gap-2.5 rounded-lg border border-border bg-muted/25 px-3.5 py-2.5 text-xs font-medium text-foreground">
            <input
              type="checkbox"
              checked={override}
              onChange={(e) => setOverride(e.target.checked)}
            />
            覆盖所有已接入 VPS 的本地策略
          </label>
          {override && (
            <PolicyFields compact value={policy} change={setPolicy} />
          )}
          <Button type="submit" disabled={busy}>保存总控策略</Button>
        </form>
        </CardContent>
      </Card>
    </div>
  );
}
