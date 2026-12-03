import { useCallback, useEffect, useState, type ReactNode } from "react";
import {
  Code2,
  KeyRound,
  Fingerprint,
  Plus,
  Smartphone,
  ShieldCheck,
  Trash2,
  UserPlus,
} from "lucide-react";
import { Button } from "./ui/button";
import { Badge } from "./ui/badge";
import {
  Card,
  CardContent,
  CardHeader,
  CardHeading,
  CardTitle,
  CardToolbar,
} from "./ui/card";
import { Input } from "./ui/input";
import {
  Field,
  InfoTip,
  Modal,
  CopyButton,
  field,
  stamp,
  Status,
  errorText,
  roleNames,
} from "./shared";
import { QR, SubscriptionFields, SubscriptionRecords, subscriptionSettings, useRoutingProfiles } from "./access-dialog";
import { api } from "../api";
import { registerPasskey } from "../passkey";
import type { AutomationScope, AutomationToken, PanelState, SecurityAudit } from "../types";

type Member = {
  id: string;
  name: string;
  role: "ops" | "finance" | "viewer";
  created_at: number;
  revoked_at: number;
};

function Proof({ otp }: { otp: boolean }) {
  return (
    <>
      <Field label="当前管理员密钥">
        <Input
          name="token"
          type="password"
          autoComplete="current-password"
          required
        />
      </Field>
      {otp && (
        <Field label="动态验证码或恢复码">
          <Input name="code" autoComplete="one-time-code" required />
        </Field>
      )}
    </>
  );
}

function TotpSetup({
  close,
  saved,
}: {
  close: () => void;
  saved: () => Promise<void>;
}) {
  const [setup, setSetup] = useState<{ secret: string; url: string } | null>(
    null,
  );
  const [codes, setCodes] = useState<string[]>([]);
  return (
    <Modal
      title="绑定身份验证器"
      description="使用验证器 App 扫描二维码并输入 6 位验证码完成绑定。"
      submit={codes.length ? undefined : setup ? "验证并启用" : "开始绑定"}
      close={close}
      action={async (data) => {
        if (!setup)
          setSetup(
            await api("/security/totp/start", "POST", {
              token: field(data, "token"),
            }),
          );
        else {
          const result = await api<{ recovery_codes: string[] }>(
            "/security/totp/finish",
            "POST",
            { code: field(data, "code") },
          );
          setCodes(result.recovery_codes);
          await saved();
        }
      }}
    >
      {codes.length ? (
        <>
          <p className="rounded-lg border border-emerald-500/30 bg-emerald-500/10 p-3 text-xs text-foreground">
            二步验证已启用。请离线妥善保存以下一次性恢复码。
          </p>
          <pre className="secret">{codes.join("\n")}</pre>
          <CopyButton value={codes.join("\n")} label="复制恢复码" />
        </>
      ) : setup ? (
        <>
          <QR value={setup.url} />
          <details className="details">
            <summary>手动输入密钥</summary>
            <div className="mt-3.5 space-y-2.5">
              <pre className="secret">{setup.secret}</pre>
              <CopyButton size="sm" value={setup.secret} />
            </div>
          </details>
          <Field label="6 位验证码">
            <Input
              name="code"
              inputMode="numeric"
              autoComplete="one-time-code"
              pattern="[0-9]{6}"
              maxLength={6}
              required
            />
          </Field>
        </>
      ) : (
        <Proof otp={false} />
      )}
    </Modal>
  );
}

function Members({ otp }: { otp: boolean }) {
  const [members, setMembers] = useState<Member[] | null>(null);
  const [error, setError] = useState("");
  const [modal, setModal] = useState<ReactNode>(null);
  const close = () => setModal(null);

  const load = useCallback(async () => {
    try {
      const value = await api<{ members: Member[] }>("/security/members");
      setMembers(value.members);
      setError("");
    } catch (e) {
      setError(errorText(e));
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  return (
    <Card>
      <CardHeader className="gap-3">
        <CardHeading className="flex items-center gap-1.5 space-y-0">
          <CardTitle>运营成员</CardTitle>
          <InfoTip>
            每位成员使用独立登录密钥，无需管理员二步验证码；撤销成员仅终止其登录权限，保留既有操作台账。
          </InfoTip>
        </CardHeading>
        <CardToolbar>
          <Button
            size="sm"
            variant="outline"
            onClick={() =>
              setModal(
                <Modal
                  title="新建运营成员"
                  submit="生成成员密钥"
                  close={close}
                  action={async (data) => {
                    const result = await api<{ member: Member; token: string }>(
                      "/security/members",
                      "POST",
                      {
                        name: field(data, "name"),
                        role: field(data, "role"),
                        token: field(data, "token"),
                        code: field(data, "code"),
                      },
                    );
                    setModal(
                      <Modal
                        title="成员密钥（仅显示一次）"
                        description={`${result.member.name} · ${roleNames[result.member.role]}`}
                        close={close}
                      >
                        <p className="muted">
                          请立即复制并私下交付该成员；关闭窗口后将无法再次查看明文。
                        </p>
                        <pre className="secret">{result.token}</pre>
                        <CopyButton
                          value={result.token}
                          label="复制成员密钥"
                        />
                      </Modal>,
                    );
                    await load();
                  }}
                >
                  <Field label="成员名称">
                    <Input
                      name="name"
                      required
                      maxLength={80}
                      autoComplete="off"
                    />
                  </Field>
                  <Field
                    label="成员角色"
                    hint="只读：查看脱敏状态 · 运维：监控诊断与下发维护 · 财务：客户账单与开通续费"
                  >
                    <select
                      name="role"
                      className="select"
                      defaultValue="viewer"
                    >
                      <option value="viewer">只读</option>
                      <option value="ops">运维</option>
                      <option value="finance">财务</option>
                    </select>
                  </Field>
                  <Proof otp={otp} />
                </Modal>,
              )
            }
          >
            <UserPlus />
            新建成员
          </Button>
        </CardToolbar>
      </CardHeader>

      <CardContent className="space-y-3">
        {error && (
          <p role="alert" className="text-xs text-destructive">
            {error}
          </p>
        )}
        {members === null ? (
          <p className="muted">正在读取成员列表…</p>
        ) : !members.length ? (
          <p className="muted">暂未添加协作运营成员。</p>
        ) : (
          members.map((member) => (
            <div
              key={member.id}
              className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-border bg-muted/20 px-4 py-3"
            >
              <div className="min-w-0">
                <div className="flex items-center gap-2">
                  <p className="break-all text-xs font-semibold text-foreground">
                    {member.name}
                  </p>
                  <Badge variant="primary" appearance="light" size="xs">
                    {roleNames[member.role]}
                  </Badge>
                  <Badge
                    variant={member.revoked_at ? "secondary" : "success"}
                    appearance="light"
                    size="xs"
                  >
                    {member.revoked_at ? "已撤销" : "有效"}
                  </Badge>
                </div>
                <p className="mt-1 text-[11px] text-muted-foreground tabular-nums">
                  创建于 {stamp(member.created_at)}
                  {member.revoked_at ? ` · 撤销于 ${stamp(member.revoked_at)}` : ""}
                </p>
              </div>
              {!member.revoked_at && (
                <Button
                  variant="outline"
                  size="sm"
                  onClick={() =>
                    setModal(
                      <Modal
                        title="撤销成员"
                        description={`停用「${member.name}」的密钥与登录会话。`}
                        submit="确认撤销成员"
                        close={close}
                        action={async (data) => {
                          await api(
                            `/security/members/${member.id}/revoke`,
                            "POST",
                            {
                              token: field(data, "token"),
                              code: field(data, "code"),
                            },
                          );
                          await load();
                          close();
                        }}
                      >
                        <Proof otp={otp} />
                      </Modal>,
                    )
                  }
                >
                  撤销成员
                </Button>
              )}
            </div>
          ))
        )}
      </CardContent>
      {modal}
    </Card>
  );
}

function AuditPanel({ sessionEnded }: { sessionEnded: () => void }) {
  const [audit, setAudit] = useState<SecurityAudit>();
  const [error, setError] = useState("");
  const load = useCallback(async () => {
    try { setAudit(await api<SecurityAudit>("/security/audit")); setError(""); }
    catch (e) { setError(errorText(e)); }
  }, []);
  useEffect(() => { void load(); }, [load]);
  const kick = async (session: SecurityAudit["sessions"][number]) => {
    if (!window.confirm(`结束${session.current ? "当前" : session.name + " 的"}会话？`)) return;
    try {
      await api(`/security/sessions/${session.id}`, "DELETE");
      if (session.current) sessionEnded();
      else await load();
    } catch (e) { setError(errorText(e)); }
  };
  return <Card>
    <CardHeader><CardTitle>活跃会话与操作审计</CardTitle>
      <CardToolbar><Button size="sm" variant="outline" onClick={() => void load()}>刷新</Button></CardToolbar>
    </CardHeader>
    <CardContent className="space-y-3 text-xs">
      {error && <p role="alert" className="text-destructive">{error}</p>}
      {audit && <>
        <h3>活跃会话（{audit.sessions.length}）</h3>
        <ul className="max-h-52 overflow-y-auto">{audit.sessions.map((s) => <li key={s.id} className="flex items-center justify-between gap-2 py-1">
          <span>{s.name} · {roleNames[s.role]}{s.current && " · 当前会话"}{s.delegated && " · 总控委托"} · {stamp(s.expires_at)} 到期</span>
          <Button size="sm" variant="ghost" onClick={() => void kick(s)}>踢出</Button>
        </li>)}</ul>
        <details><summary>最近操作审计（{audit.events.length}）</summary>
          <ul className="mt-2 max-h-64 space-y-1 overflow-y-auto">{audit.events.map((e) => <li key={e.id}>
            {stamp(e.at)} · {e.actor.name} · {e.method} {e.path} {e.target} · {e.response_status}
          </li>)}</ul>
        </details>
      </>}
    </CardContent>
  </Card>;
}

export function SecuritySettings({
  state,
  saved,
  sessionEnded,
}: {
  state: PanelState;
  saved: () => Promise<void>;
  sessionEnded: (token?: string) => void;
}) {
  const [modal, setModal] = useState<ReactNode>(null);
  const close = () => setModal(null);
  const security = state.security;
  const routing = useRoutingProfiles(state.subscriptions.length > 0);
  const passkeyAvailable =
    window.isSecureContext && Boolean(window.PublicKeyCredential);

  const proof = (data: FormData) => ({
    token: field(data, "token"),
    code: field(data, "code"),
  });

  return (
    <div className="space-y-6">
      <AuditPanel sessionEnded={sessionEnded} />
      <div className="grid gap-5 xl:grid-cols-3">
        <Card>
          <CardHeader>
            <CardTitle className="flex items-center gap-2">
              <span className="inline-flex size-7 items-center justify-center rounded-lg bg-primary/10 text-primary">
                <KeyRound className="size-4" />
              </span>
              管理员密钥
            </CardTitle>
          </CardHeader>
          <CardContent className="flex flex-col justify-between gap-4">
            <p className="text-xs leading-relaxed text-muted-foreground">
              轮换主管理员登录密钥并立即注销所有旧会话。
            </p>
            <div>
              <Button
                variant="outline"
                onClick={() =>
                  setModal(
                    <Modal
                      title="修改管理员密钥"
                      description="更新后旧会话立即失效，请妥善保存新生成的密钥。"
                      close={close}
                      submit="更新密钥"
                      action={async (data) => {
                        const result = await api<{ token: string }>(
                          "/security/token",
                          "POST",
                          {
                            ...proof(data),
                            new_token: field(data, "new_token"),
                          },
                        );
                        sessionEnded(result.token);
                      }}
                    >
                      <Proof otp={security.totp_enabled} />
                      <Field
                        label="新密钥"
                        hint="至少 32 字符；留空自动生成高强度随机密钥"
                      >
                        <Input
                          name="new_token"
                          type="password"
                          minLength={32}
                          maxLength={512}
                          autoComplete="new-password"
                        />
                      </Field>
                    </Modal>,
                  )
                }
              >
                修改密钥
              </Button>
            </div>
          </CardContent>
        </Card>

        <Card>
          <CardHeader>
            <CardTitle className="flex items-center gap-2">
              <span className="inline-flex size-7 items-center justify-center rounded-lg bg-violet-500/10 text-violet-600 dark:text-violet-400">
                <Smartphone className="size-4" />
              </span>
              动态验证码
            </CardTitle>
            <Status tone={security.totp_enabled ? "good" : "muted"}>
              {security.totp_enabled
                ? `已启用 · 余 ${security.recovery_remaining} 恢复码`
                : "尚未启用"}
            </Status>
          </CardHeader>
          <CardContent className="flex flex-col justify-between gap-4">
            <p className="text-xs leading-relaxed text-muted-foreground">
              管理员密钥登录时校验 TOTP 六位动态口令。
            </p>
            <div>
              {security.totp_enabled ? (
                <Button
                  variant="outline"
                  onClick={() =>
                    setModal(
                      <Modal
                        title="关闭二步验证"
                        description="关闭后需重新登录控制台。"
                        submit="验证并关闭"
                        close={close}
                        action={async (data) => {
                          await api(
                            "/security/totp/disable",
                            "POST",
                            proof(data),
                          );
                          sessionEnded();
                        }}
                      >
                        <Proof otp />
                      </Modal>,
                    )
                  }
                >
                  关闭二步验证
                </Button>
              ) : (
                <Button
                  variant="outline"
                  onClick={() =>
                    setModal(<TotpSetup close={close} saved={saved} />)
                  }
                >
                  绑定身份验证器
                </Button>
              )}
            </div>
          </CardContent>
        </Card>

        <Card>
          <CardHeader>
            <CardTitle className="flex items-center gap-2">
              <span className="inline-flex size-7 items-center justify-center rounded-lg bg-emerald-500/10 text-emerald-600 dark:text-emerald-400">
                <Fingerprint className="size-4" />
              </span>
              Passkey 通行密钥
            </CardTitle>
            {security.passkeys.length > 0 && (
              <Badge variant="success" appearance="light" size="sm">
                已绑 {security.passkeys.length} 个
              </Badge>
            )}
          </CardHeader>
          <CardContent className="space-y-4">
            <p className="text-xs leading-relaxed text-muted-foreground">
              使用指纹、面容或硬件安全密钥一键免密登录。
            </p>
            <div>
              <Button
                variant="outline"
                disabled={!passkeyAvailable}
                onClick={() =>
                  setModal(
                    <Modal
                      title="添加 Passkey"
                      description={`绑定至当前域名 ${location.origin}`}
                      submit="验证并绑定"
                      close={close}
                      action={async (data) => {
                        await registerPasskey({
                          ...proof(data),
                          name: field(data, "name"),
                          origin: location.origin,
                        });
                        await saved();
                        close();
                      }}
                    >
                      <Field label="凭据名称">
                        <Input
                          name="name"
                          placeholder="例如：MacBook Pro / YubiKey"
                          maxLength={80}
                          required
                        />
                      </Field>
                      <Proof otp={security.totp_enabled} />
                    </Modal>,
                  )
                }
              >
                添加 Passkey
              </Button>
              {!passkeyAvailable && (
                <p className="mt-2 text-xs text-amber-600 dark:text-amber-400">
                  需通过 HTTPS 域名或本机 localhost 访问面板方可绑定 Passkey。
                </p>
              )}
            </div>

            {security.passkeys.length > 0 && (
              <div className="space-y-2 border-t border-border pt-3">
                {security.passkeys.map((p) => (
                  <div
                    key={p.id}
                    className="flex items-center justify-between gap-2 rounded-lg border border-border bg-muted/25 px-3 py-2"
                  >
                    <div className="min-w-0">
                      <p className="truncate text-xs font-semibold text-foreground">
                        {p.name}
                      </p>
                      <p className="text-[11px] text-muted-foreground tabular-nums">
                        {stamp(p.created)}
                      </p>
                    </div>
                    <Button
                      variant="ghost"
                      size="icon"
                      className="size-7"
                      aria-label={`删除 ${p.name}`}
                      onClick={() =>
                        setModal(
                          <Modal
                            title="撤销 Passkey"
                            description={`撤销后「${p.name}」无法再用于登录，其他活跃会话也将同步下线。`}
                            submit="验证并撤销"
                            close={close}
                            action={async (data) => {
                              await api("/security/passkey/remove", "POST", {
                                ...proof(data),
                                id: p.id,
                              });
                              await saved();
                              close();
                            }}
                          >
                            <Proof otp={security.totp_enabled} />
                          </Modal>,
                        )
                      }
                    >
                      <Trash2 className="size-3.5" />
                    </Button>
                  </div>
                ))}
              </div>
            )}
          </CardContent>
        </Card>
      </div>

      <Members otp={security.totp_enabled} />

      <AutomationTokens otp={security.totp_enabled} />

      <Card>
        <CardHeader>
          <CardHeading className="flex items-center gap-1.5 space-y-0">
            <ShieldCheck className="size-4 text-primary" />
            <CardTitle>已签发订阅与应急恢复</CardTitle>
          </CardHeading>
        </CardHeader>
        <CardContent className="space-y-4">
          {state.subscriptions.length ? (
            <div className="space-y-2">
              {routing.error && <p role="alert" className="text-sm text-destructive">{routing.error}</p>}
              {state.subscriptions.map((s) => (
                <div
                  key={s.id}
                  className="space-y-3 rounded-xl border border-border bg-muted/20 px-4 py-3"
                >
                  <div className="min-w-0">
                    <p className="break-all text-xs font-semibold text-foreground">
                      {s.name}
                    </p>
                    <p className="mt-0.5 text-[11px] text-muted-foreground tabular-nums">
                      包含 {s.line_ids.length} 条线路 · {s.external_ids?.length ?? 0} 个外部代理 · 创建于 {stamp(s.created)}
                    </p>
                  </div>
                  <div className="flex flex-wrap gap-1.5">
                    <Badge variant="secondary">{s.routing_profile_id
                      ? routing.profiles?.find((p) => p.id === s.routing_profile_id)?.name ?? s.routing_profile_id
                      : "经典基础模板"}</Badge>
                    {s.policy?.max_devices && <Badge variant="secondary">限 {s.policy.max_devices} 台设备</Badge>}
                    {s.policy?.expires_at && <Badge variant={s.policy.expires_at <= state.time ? "destructive" : "secondary"}>
                      {s.policy.expires_at <= state.time ? "已过期" : "到期"} · {stamp(s.policy.expires_at)}
                    </Badge>}
                    {!!s.policy?.allowed_ua?.length && <Badge variant="secondary" className="max-w-full whitespace-normal break-all">允许 UA · {s.policy.allowed_ua.join(", ")}</Badge>}
                    {!!s.policy?.blocked_ua?.length && <Badge variant="secondary" className="max-w-full whitespace-normal break-all">屏蔽 UA · {s.policy.blocked_ua.join(", ")}</Badge>}
                  </div>
                  <SubscriptionRecords subscription={s} saved={saved} onEdit={() => setModal(
                    <Modal title="编辑订阅" close={close} submit="保存设置" action={async (data) => {
                      await api(`/subscriptions/${s.id}`, "PUT", subscriptionSettings(data));
                      await saved();
                      close();
                    }}>
                      <SubscriptionFields name={s.name} policy={s.policy} lines={state.lines} selected={s.line_ids}
                        externals={state.externals} selectedExternals={s.external_ids || []} profileId={s.routing_profile_id} />
                    </Modal>
                  )} />
                  <div className="flex flex-wrap gap-2">
                    <Button size="sm" variant="outline" disabled={!s.clients?.length && !s.rejected?.length}
                      onClick={() => setModal(
                        <Modal title="重置设备" description={`清除「${s.name}」的设备绑定和拦截记录，允许客户端重新绑定。`}
                          close={close} submit="重置设备" action={async () => {
                            await api(`/subscriptions/${s.id}/reset`, "POST");
                            await saved();
                            close();
                          }} />
                      )}>重置设备</Button>
                    <Button
                      size="sm"
                      variant="outline"
                      className="shrink-0"
                      onClick={() =>
                        setModal(
                          <Modal
                            title="撤销订阅"
                            description={`撤销「${s.name}」后订阅链接立即失效（已拉取的节点凭据不受影响）。`}
                            submit="撤销订阅"
                            close={close}
                            action={async () => {
                              await api(`/subscriptions/${s.id}`, "DELETE");
                              await saved();
                              close();
                            }}
                          />,
                        )
                      }
                    >
                      撤销
                    </Button>
                  </div>
                </div>
              ))}
            </div>
          ) : (
            <p className="text-xs text-muted-foreground">
              暂无订阅链接（可在代理列表「分享配置 → 订阅链接」中按需生成）。
            </p>
          )}

          <div className="rounded-lg border border-border/70 bg-muted/30 px-3.5 py-2.5 text-xs text-muted-foreground">
            锁死登录凭据时，可在面板服务器终端运行{" "}
            <code className="rounded bg-card px-1.5 py-0.5 font-mono text-[11px] text-foreground">
              chainctl
            </code>{" "}
            选择「重置登录安全」进行应急恢复。
          </div>
        </CardContent>
      </Card>

      {modal}
    </div>
  );
}

const SCOPE_META: { id: AutomationScope; label: string; desc: string }[] = [
  { id: "state:read", label: "状态只读 (state:read)", desc: "读取节点健康、流量与监控摘要（不含连接密钥）" },
  { id: "lines:write", label: "线路与落地 (lines:write)", desc: "创建 / 幂等克隆 / 启停 / 发布代理线路与外部落地" },
  { id: "subscriptions:write", label: "订阅管理 (subscriptions:write)", desc: "创建、更新、重置与撤销订阅链接" },
  { id: "rentals:write", label: "客户与租期 (rentals:write)", desc: "维护客户档案、订单创建 / 确认收款与租期续费" },
];

function AutomationTokens({ otp }: { otp: boolean }) {
  const [tokens, setTokens] = useState<AutomationToken[] | null>(null);
  const [error, setError] = useState("");
  const [modal, setModal] = useState<ReactNode>(null);
  const close = () => setModal(null);

  const load = useCallback(async () => {
    try {
      const value = await api<{ tokens: AutomationToken[] }>("/security/automation-tokens");
      setTokens(value.tokens);
      setError("");
    } catch (e) {
      setError(errorText(e));
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const nowSec = Math.floor(Date.now() / 1000);
  const baseUrl = location.origin;
  const curlExample = `# 1. 读取面板状态摘要\ncurl -fsSL -H "Authorization: Bearer cat_替换为你的令牌" "${baseUrl}/api/state"\n\n# 2. 幂等创建代理线路（写请求需附带 X-Chain-Request: 1；相同 request_id 超时重试不会重复建线）\ncurl -fsSL -X POST "${baseUrl}/api/lines" \\\n  -H "Authorization: Bearer cat_替换为你的令牌" \\\n  -H "X-Chain-Request: 1" \\\n  -H "Content-Type: application/json" \\\n  -d '{"request_id":"order-10001","name":"客户专线","hops":[{"node_id":"替换为节点ID"}],"access":{"protocol":"vless","reality":{"target":"www.microsoft.com:443","server_name":"www.microsoft.com"}}}'\n\n# 3. 应用待发布配置\ncurl -fsSL -X POST "${baseUrl}/api/publish" -H "Authorization: Bearer cat_替换为你的令牌" -H "X-Chain-Request: 1"`;

  return (
    <Card>
      <CardHeader className="gap-3">
        <CardHeading className="flex items-center gap-1.5 space-y-0">
          <Code2 className="size-4 text-primary" />
          <CardTitle>自动化 API 令牌与接口速查</CardTitle>
          <InfoTip>
            按最小权限签发带有效期的 Bearer 令牌，供发卡系统、探针面板或运维脚本调用；安全配置与多节点总控管理接口始终禁止令牌访问，所有写操作记入操作审计。
          </InfoTip>
        </CardHeading>
        <CardToolbar>
          <Button
            size="sm"
            variant="outline"
            onClick={() =>
              setModal(
                <CreateAutomationTokenModal
                  otp={otp}
                  close={close}
                  created={async (record, raw) => {
                    await load();
                    setModal(
                      <Modal
                        title="自动化 API 令牌（仅显示一次）"
                        description={record.name}
                        close={close}
                      >
                        <p className="muted">
                          请立即复制保存。关闭窗口后仅保留哈希摘要，无法再次查看明文令牌。
                        </p>
                        <pre className="secret">{raw}</pre>
                        <CopyButton value={raw} label="复制 API 令牌" />
                      </Modal>,
                    );
                  }}
                />,
              )
            }
          >
            <Plus />
            签发 API 令牌
          </Button>
        </CardToolbar>
      </CardHeader>

      <CardContent className="space-y-4">
        {error && (
          <p role="alert" className="text-xs text-destructive">
            {error}
          </p>
        )}
        {tokens === null ? (
          <p className="muted">正在读取 API 令牌列表…</p>
        ) : !tokens.length ? (
          <p className="muted">暂未签发自动化 API 令牌。</p>
        ) : (
          <div className="space-y-2">
            {tokens.map((tok) => {
              const expired = !tok.revoked_at && tok.expires_at > 0 && tok.expires_at <= nowSec;
              return (
                <div
                  key={tok.id}
                  className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-border bg-muted/20 px-4 py-3"
                >
                  <div className="min-w-0 space-y-1">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <span className="break-all text-xs font-semibold text-foreground">{tok.name}</span>
                      <Badge
                        variant={tok.revoked_at ? "secondary" : expired ? "destructive" : "success"}
                        appearance="light"
                        size="xs"
                      >
                        {tok.revoked_at ? "已吊销" : expired ? "已过期" : "有效"}
                      </Badge>
                      {tok.scopes.map((s) => (
                        <Badge key={s} variant="primary" appearance="light" size="xs">
                          {s}
                        </Badge>
                      ))}
                    </div>
                    <p className="text-[11px] text-muted-foreground tabular-nums">
                      创建于 {stamp(tok.created_at)}
                      {" · "}
                      {tok.expires_at ? `到期 ${stamp(tok.expires_at)}` : "长期有效"}
                      {tok.last_used_at ? ` · 最近调用 ${stamp(tok.last_used_at)}` : " · 尚未调用"}
                    </p>
                  </div>
                  {!tok.revoked_at && (
                    <Button
                      size="sm"
                      variant="outline"
                      onClick={() =>
                        setModal(
                          <Modal
                            title="吊销自动化 API 令牌"
                            description={`确认吊销「${tok.name}」？吊销后使用该令牌的脚本将立即收到 401 拒绝。`}
                            submit="验证并吊销"
                            close={close}
                            action={async (data) => {
                              await api(`/security/automation-tokens/${encodeURIComponent(tok.id)}/revoke`, "POST", {
                                token: field(data, "token"),
                                code: field(data, "code"),
                              });
                              await load();
                              close();
                            }}
                          >
                            <Proof otp={otp} />
                          </Modal>,
                        )
                      }
                    >
                      吊销
                    </Button>
                  )}
                </div>
              );
            })}
          </div>
        )}

        <details className="details">
          <summary>内置 API 权限对照与幂等调用示例</summary>
          <div className="mt-3.5 space-y-3 text-xs text-muted-foreground">
            <p>
              调用方式：在 HTTP 请求头携带{" "}
              <code className="rounded bg-card px-1.5 py-0.5 font-mono text-[11px] text-foreground">
                Authorization: Bearer cat_...
              </code>
              ，非 GET 写操作同步携带{" "}
              <code className="rounded bg-card px-1.5 py-0.5 font-mono text-[11px] text-foreground">
                X-Chain-Request: 1
              </code>
              。
            </p>
            <ul className="space-y-1">
              {SCOPE_META.map((s) => (
                <li key={s.id}>
                  <strong className="text-foreground">{s.label}</strong>：{s.desc}
                </li>
              ))}
            </ul>
            <pre className="mono max-h-56 overflow-auto whitespace-pre-wrap break-all rounded-lg bg-zinc-950 p-3 text-[11px] leading-relaxed text-zinc-200">
              {curlExample}
            </pre>
            <CopyButton size="sm" value={curlExample} label="复制 curl 示例" />
          </div>
        </details>
      </CardContent>
      {modal}
    </Card>
  );
}

function CreateAutomationTokenModal({
  otp,
  close,
  created,
}: {
  otp: boolean;
  close: () => void;
  created: (record: AutomationToken, token: string) => Promise<void>;
}) {
  const [scopes, setScopes] = useState<AutomationScope[]>(["state:read"]);
  const toggleScope = (scope: AutomationScope, checked: boolean) => {
    setScopes((prev) => (checked ? [...new Set([...prev, scope])] : prev.filter((item) => item !== scope)));
  };
  return (
    <Modal
      title="签发自动化 API 令牌"
      submit="验证并签发"
      close={close}
      action={async (data) => {
        if (!scopes.length) throw new Error("请至少勾选一项 API 作用域。");
        const days = Number(field(data, "expires_in_days"));
        const res = await api<{ record: AutomationToken; token: string }>(
          "/security/automation-tokens",
          "POST",
          {
            name: field(data, "name"),
            scopes,
            expires_in_days: days > 0 ? days : null,
            token: field(data, "token"),
            code: field(data, "code"),
          },
        );
        await created(res.record, res.token);
      }}
    >
      <div className="grid gap-3.5 sm:grid-cols-2">
        <Field label="令牌用途名称">
          <Input name="name" placeholder="例如：发卡机器人 / 状态大屏" maxLength={80} required />
        </Field>
        <Field label="有效期">
          <select name="expires_in_days" className="select" defaultValue="90">
            <option value="30">30 天</option>
            <option value="90">90 天（推荐）</option>
            <option value="365">365 天</option>
            <option value="0">长期有效（手动吊销）</option>
          </select>
        </Field>
      </div>
      <Field label="授权作用域（最小权限原则）">
        <div className="space-y-2 rounded-xl border border-border bg-muted/20 p-3">
          {SCOPE_META.map((item) => (
            <label key={item.id} className="flex items-start gap-2 text-xs">
              <input
                type="checkbox"
                className="mt-0.5"
                checked={scopes.includes(item.id)}
                onChange={(e) => toggleScope(item.id, e.target.checked)}
              />
              <span>
                <strong className="text-foreground">{item.label}</strong>
                <span className="block text-[11px] text-muted-foreground">{item.desc}</span>
              </span>
            </label>
          ))}
        </div>
      </Field>
      <Proof otp={otp} />
    </Modal>
  );
}
