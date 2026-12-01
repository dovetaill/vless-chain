import { FleetLineEditor } from "./fleet-lines";
import { FleetNavigation } from "./fleet-navigation";
import { AccessPolicyEditor } from "./sharing";
import type { PanelState } from "../types";
import { remoteNow } from "./fleet-state";
import { FleetOverview } from "./fleet-overview";
import { FleetLists } from "./fleet-lists";
import { FleetTasks, FleetTaskDetail } from "./fleet-tasks";
import { FleetSettings } from "./fleet-settings";
import { FleetVpsDetail } from "./fleet-vps";
import "./fleet.css";
import { useFleet } from "./use-fleet";

export function Fleet({ state }: { state: PanelState }) {
  const view = useFleet(state);
  const {
    tab, editor, freshState, modal, accessTarget, accessLine, accessRemote, now, setAccessTarget,
    taskId, activeDetail,
  } = view;
  return (
    <div className="fleet-workspace">
      <FleetNavigation view={view} />
      {tab === "overview" && <FleetOverview view={view} />}

      {["vps", "lines", "externals"].includes(tab) && <FleetLists view={view} />}

      {tab === "tasks" && <FleetTasks view={view} />}

      {tab === "settings" && <FleetSettings view={view} />}

      {activeDetail && <FleetVpsDetail view={view} />}

      {taskId && <FleetTaskDetail key={taskId} view={view} />}

      {editor && <FleetLineEditor view={view} />}

      {modal}
      {accessTarget && accessLine && accessRemote && <AccessPolicyEditor
        line={accessLine} now={Math.floor(remoteNow(accessRemote, now))} request={accessTarget.request}
        close={() => setAccessTarget(undefined)} saved={async () => { await freshState(accessRemote); }}
      />}
    </div>
  );
}
