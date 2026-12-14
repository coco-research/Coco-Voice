import React, { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { commands } from "../../bindings.meetings";
import { useSettings } from "../../hooks/useSettings";

const HALF_CIRCLE = "◐";

export function useAgentAccessEnabled(
  active = true,
  refreshKey?: unknown,
): boolean {
  const { settings } = useSettings();
  const [fromIpc, setFromIpc] = useState<boolean | null>(null);

  useEffect(() => {
    if (!active || typeof commands.agentAccessState !== "function") return;
    let cancelled = false;
    void commands
      .agentAccessState()
      .then((res) => {
        if (!cancelled && res.status === "ok") setFromIpc(res.data.enabled);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [active, refreshKey]);

  const saved = (settings as { agent_access_enabled?: boolean } | null)
    ?.agent_access_enabled;
  return typeof saved === "boolean" ? saved : Boolean(fromIpc);
}

export const AgentAccessActiveNotice: React.FC = () => {
  const { t } = useTranslation();
  return (
    <p
      data-testid="agent-access-active-notice"
      className="flex items-baseline gap-1.5 text-[13px] leading-[18px] font-medium text-text"
    >
      <span
        aria-hidden="true"
        className="text-[11px] leading-none text-logo-primary"
      >
        {HALF_CIRCLE}
      </span>
      <span>
        {t(
          "meetings.agent.activeBeforeCaptureNotice",
          "Agent access is on: your AI agent can read this meeting as it's transcribed.",
        )}
      </span>
    </p>
  );
};
