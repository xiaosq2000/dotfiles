// Managed by chezmoi from private_dot_pi/private_agent/extensions/dotfiles-notify.ts.
// Delegates Pi agent_settled notifications to ~/.agents/hooks/agent-notify.py
// so Pi shares the same notification behaviour as Claude Code, Codex, and agy.

import { execFile } from "node:child_process";
import os from "node:os";
import path from "node:path";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

const AGENT_NOTIFY = path.join(os.homedir(), ".agents/hooks/agent-notify.py");

export default function (pi: ExtensionAPI) {
  const marker = "__dotfilesNotifyExtensionLoaded";
  if ((globalThis as Record<string, unknown>)[marker]) {
    return;
  }
  (globalThis as Record<string, unknown>)[marker] = true;

  pi.on("agent_settled", (event, ctx) => {
    if ((event as { aborted?: boolean })?.aborted) return;
    if ((ctx as { mode?: string })?.mode !== "tui") return;
    const project = path.basename(process.cwd());
    const body = project ? `Ready in ${project}` : "Ready for input";
    const child = execFile("python3", [AGENT_NOTIFY, "--agent", "Pi", "--body", body], {
      timeout: 2_000,
    });
    child.unref?.();
  });
}
