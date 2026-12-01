import { type ReactNode } from "react";
import type { Line } from "../types";
import { Badge } from "./ui/badge";
import { bytes } from "./shared";
import { mismatch, type Remote } from "./fleet-state";


export const lineKey = (r: Remote, line: Line) => `${r.id}:${line.id}`;
export const rate = (value: number, valid: boolean) =>
  valid ? `${bytes(value)}/s` : "—";

export function lineStatusTone(label: string): "good" | "warn" | "bad" | "info" | "muted" {
  if (label === "已启用") return "good";
  if (label === "已停用") return "muted";
  if (label.includes("失败") || label.includes("异常")) return "bad";
  if (label.includes("待生效")) return "info";
  return "warn";
}

export function Versions({ remote: r }: { remote: Remote }) {
  return (
    <span className="inline-flex flex-wrap items-center gap-1.5 text-xs text-muted-foreground">
      <span>
        面板 {r.snapshot?.version || "未知"} · Agent{" "}
        {r.snapshot?.agent_version || "版本未知（尚未上报）"}
      </span>
      {mismatch(r) && (
        <Badge variant="warning" appearance="light" size="xs">
          版本不一致
        </Badge>
      )}
    </span>
  );
}

export const fleetTable = (label: string, children: ReactNode) => (
    <div
      className="overflow-x-auto fleet-responsive"
      tabIndex={0}
      role="region"
      aria-label={label}
    >
      {children}
    </div>
  );
