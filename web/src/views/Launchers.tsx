import type * as React from "react";
import { RefreshCw } from "lucide-react";
import { CopyButton } from "@/components/CopyButton";
import { Button, Card, EmptyState, Loading, Note } from "@/components/ui";
import { useGateway } from "@/hooks/gateway";
import { useResource } from "@/hooks/useResource";
import type { LauncherStorage } from "@/lib/api";
import { useI18n } from "@/lib/i18n";

const names: Record<string, string> = {
  cx: "Codex CLI", cxa: "Codex App", cc: "Claude Code", cd: "Claude Desktop",
  oc: "OpenCode", omp: "Oh My Pi", pi: "Pi", dsh: "DeepSeek Harness",
};

function DirectoryList({ rows, prefix }: { rows: LauncherStorage[]; prefix: string }): React.JSX.Element {
  const { m } = useI18n();
  return (
    <ul className="m-0 list-none divide-y divide-line p-0">
      {rows.map((row) => {
        const command = row.profile_id ? `${prefix} cxa --history-profile ${row.profile_id}` : `${prefix} ${row.launcher}`;
        return (
          <li key={row.launcher + row.path} className="grid min-w-0 gap-x-5 gap-y-1.5 py-3 first:pt-0 last:pb-0 md:grid-cols-[9rem_minmax(0,1fr)_auto] md:items-center">
            <div className="font-medium text-fg">{names[row.launcher] ?? row.launcher}</div>
            <div className="min-w-0">
              <code className="text-[12px] text-fg-2 [overflow-wrap:anywhere]">{row.path}</code>
              <div className="flex items-center gap-1">
                <code className="text-[11.5px] text-fg-3 [overflow-wrap:anywhere]">{command}</code>
                <CopyButton value={command} title={`${m.common.copy} · ${command}`} />
              </div>
            </div>
            <span className="text-[12px] text-fg-3">{row.present ? m.shell.storage.present : m.shell.storage.absent}</span>
          </li>
        );
      })}
    </ul>
  );
}

export function LaunchersView(): React.JSX.Element {
  const { client } = useGateway();
  const { m } = useI18n();
  const t = m.shell.storage;
  const resource = useResource(() => client.launchers(), client);
  const prefix = resource.data?.command_prefix ?? "lg";
  const rows = resource.data?.directories ?? [];
  const indexed = rows.filter((r) => r.recent?.length);
  const legacy = rows.filter((r) => r.profile_id !== null);
  return (
    <>
      <Card title={t.title} sub={t.hint} actions={
        <Button disabled={resource.refreshing} onClick={resource.reload}><RefreshCw />{t.refresh}</Button>
      }>
        {resource.status === "loading" && <Loading />}
        {resource.status === "unsupported" && <EmptyState title={t.unsupported} />}
        {resource.error && <Note tone="err">{resource.error}</Note>}
        {resource.data && <DirectoryList prefix={prefix} rows={rows.filter((r) => r.profile_id === null)} />}
      </Card>
      {indexed.length > 0 && (
        <Card title={t.recent} sub={t.recentHint}>
          <ul className="m-0 list-none divide-y divide-line p-0">
            {indexed.flatMap((row) => row.recent?.map((thread) => (
              <li key={row.launcher + thread.id} className="flex flex-wrap items-center justify-between gap-2 py-2">
                <span className="min-w-0 text-fg [overflow-wrap:anywhere]">{thread.thread_name}</span>
                <span className="inline-flex items-center gap-2 text-[12px] text-fg-3">
                  {names[row.launcher]} <code>{thread.id.slice(0, 8)}</code>
                  <CopyButton value={row.launcher === "cx" ? `${prefix} cx resume ${thread.id}` : thread.id}
                    title={row.launcher === "cx" ? `${m.common.copy} · ${prefix} cx resume ${thread.id}` : `${m.common.copy} · ${thread.id}`} />
                </span>
              </li>
            )) ?? [])}
          </ul>
        </Card>
      )}
      {resource.data?.more_profiles && <Note>{t.moreProfiles}</Note>}
      {legacy.length > 0 && (
        <Card title={t.legacy} sub={t.legacyHint}><DirectoryList prefix={prefix} rows={legacy} /></Card>
      )}
    </>
  );
}
