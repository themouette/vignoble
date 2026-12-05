import type {
  AppStateResponse,
  HostUpdateResponse,
  ParcelleEntry,
  ParcellesResponse,
  QueuedTask,
  ResumeBranchAction,
  RunDetailResponse,
  RunReceipt,
} from "./types";

let activeParcelleId: string | null = null;

export function setActiveParcelleId(parcelleId: string | null): void {
  activeParcelleId = parcelleId ? parcelleId.trim() || null : null;
}

export function getActiveParcelleId(): string | null {
  return activeParcelleId;
}

function isHostOrParcelleEndpoint(path: string): boolean {
  return (
    path === "/api/parcelles" ||
    path.startsWith("/api/parcelles?") ||
    path === "/api/parcelles/plant" ||
    path.startsWith("/api/hosts/")
  );
}

function appendParcelleQuery(path: string, parcelleId: string | null): string {
  if (
    !parcelleId ||
    isHostOrParcelleEndpoint(path) ||
    /[?&]parcelle=/.test(path)
  ) {
    return path;
  }
  const sep = path.includes("?") ? "&" : "?";
  return `${path}${sep}parcelle=${encodeURIComponent(parcelleId)}`;
}

function getSessionToken(): string {
  const params = new URLSearchParams(window.location.search);
  const urlToken = params.get("token");
  if (urlToken) {
    sessionStorage.setItem("vignoble_ui_token", urlToken);
    params.delete("token");
    const nextSearch = params.toString();
    const nextUrl = `${window.location.pathname}${
      nextSearch ? `?${nextSearch}` : ""
    }${window.location.hash}`;
    window.history.replaceState(null, "", nextUrl);
    return urlToken;
  }
  return sessionStorage.getItem("vignoble_ui_token") ?? "";
}

async function request<T>(path: string, init?: RequestInit): Promise<T> {
  const token = getSessionToken();
  const headers = new Headers(init?.headers);
  if (init?.body && !headers.has("Content-Type")) {
    headers.set("Content-Type", "application/json");
  }
  if (token) {
    headers.set("X-Vignoble-Token", token);
  }
  const effectiveParcelleId = isHostOrParcelleEndpoint(path)
    ? null
    : headers.get("X-Vignoble-Parcelle")?.trim() || activeParcelleId;
  if (effectiveParcelleId) {
    headers.set("X-Vignoble-Parcelle", effectiveParcelleId);
  }

  const targetPath = appendParcelleQuery(path, effectiveParcelleId);
  const response = await fetch(targetPath, {
    ...init,
    headers,
  });

  const data = await response.json().catch(() => ({}));
  if (!response.ok) {
    throw new Error(data.error || `Request failed (${response.status})`);
  }
  return data as T;
}

export async function fetchParcelles(): Promise<ParcellesResponse> {
  return request<ParcellesResponse>("/api/parcelles");
}

export async function plantCurrentParcelle(payload?: {
  name?: string;
}): Promise<{
  ok: boolean;
  name: string;
  parcelle: ParcelleEntry;
  parcelles: ParcelleEntry[];
  default_parcelle: string | null;
  message: string;
}> {
  return request("/api/parcelles/plant", {
    method: "POST",
    body: JSON.stringify(payload ?? {}),
  });
}

export async function updateHost(
  hostKey: string
): Promise<HostUpdateResponse> {
  return request<HostUpdateResponse>(
    `/api/hosts/${encodeURIComponent(hostKey.trim())}/update`,
    {
      method: "POST",
      body: JSON.stringify({}),
    }
  );
}

export async function fetchAppState(
  parcelleId?: string | null
): Promise<AppStateResponse> {
  const targetId =
    parcelleId !== undefined ? parcelleId?.trim() || null : activeParcelleId;
  return request<AppStateResponse>(
    "/api/state",
    targetId
      ? { headers: { "X-Vignoble-Parcelle": targetId } }
      : undefined
  );
}

export async function fetchRunDetail(
  runId: string,
  markSeen = true
): Promise<RunDetailResponse> {
  return request<RunDetailResponse>(
    `/api/runs/${encodeURIComponent(runId)}?mark_seen=${markSeen ? "1" : "0"}`
  );
}

export async function enqueueTask(payload: {
  title?: string;
  prompt: string;
  branch?: string;
  base?: string;
  profile?: string;
  model?: string;
  labels?: Record<string, string[]>;
  label?: string[];
  hold?: boolean;
  no_tick?: boolean;
}): Promise<{ ok: boolean; message: string; state: AppStateResponse }> {
  return request(`/api/tasks`, {
    method: "POST",
    body: JSON.stringify(payload),
  });
}

export async function editTask(
  taskId: string,
  payload: {
    title?: string;
    prompt?: string;
    branch?: string;
    base?: string;
    profile?: string;
    model?: string;
    hold?: boolean;
    labels?: Record<string, string[]>;
    label?: string[];
    no_tick?: boolean;
    tick?: boolean;
  }
): Promise<{ ok: boolean; message: string; state: AppStateResponse }> {
  return request(`/api/tasks/${encodeURIComponent(taskId)}`, {
    method: "PUT",
    body: JSON.stringify(payload),
  });
}

export async function holdTask(
  taskId: string
): Promise<{ ok: boolean; message: string; state: AppStateResponse }> {
  return request(`/api/tasks/${encodeURIComponent(taskId)}/hold`, {
    method: "POST",
  });
}

export async function unholdTask(
  taskId: string,
  payload?: { no_tick?: boolean }
): Promise<{ ok: boolean; message: string; state: AppStateResponse }> {
  return request(`/api/tasks/${encodeURIComponent(taskId)}/unhold`, {
    method: "POST",
    body: JSON.stringify(payload ?? {}),
  });
}

export async function updateTaskLabels(
  taskId: string,
  specs: string[]
): Promise<{
  ok: boolean;
  message: string;
  task: QueuedTask;
  state: AppStateResponse;
}> {
  return request(`/api/tasks/${encodeURIComponent(taskId)}/labels`, {
    method: "PATCH",
    body: JSON.stringify({ specs }),
  });
}

export async function deleteTask(
  taskId: string
): Promise<{ ok: boolean; message: string; state: AppStateResponse }> {
  return request(`/api/tasks/${encodeURIComponent(taskId)}`, {
    method: "DELETE",
  });
}

export async function runTaskNow(
  taskId: string
): Promise<{ ok: boolean; message: string; state: AppStateResponse }> {
  return request(`/api/tasks/${encodeURIComponent(taskId)}/run-now`, {
    method: "POST",
  });
}

export async function holdRun(
  runId: string,
  payload?: { now?: boolean; timeout?: number; no_tick?: boolean }
): Promise<{ ok: boolean; message: string; state: AppStateResponse }> {
  return request(`/api/runs/${encodeURIComponent(runId)}/hold`, {
    method: "POST",
    body: JSON.stringify(payload ?? {}),
  });
}

export async function cancelRun(
  runId: string,
  release: boolean
): Promise<{ ok: boolean; message: string; state: AppStateResponse }> {
  return request(`/api/runs/${encodeURIComponent(runId)}/cancel`, {
    method: "POST",
    body: JSON.stringify({ release }),
  });
}

export async function resumeRun(
  runId: string,
  payload: {
    title?: string;
    model?: string;
    follow_up_prompt?: string;
    mode?: string;
    branch_action?: ResumeBranchAction;
    new_branch?: string;
  }
): Promise<{
  ok: boolean;
  mode: string;
  tmux_session?: string;
  attach_command?: string;
  cep?: string;
  branch?: string;
  message: string;
  state: AppStateResponse;
}> {
  return request(`/api/runs/${encodeURIComponent(runId)}/resume`, {
    method: "POST",
    body: JSON.stringify(payload),
  });
}

export async function setRunSeen(
  runId: string,
  seen: boolean
): Promise<{ ok: boolean; state: AppStateResponse }> {
  return request(
    `/api/runs/${encodeURIComponent(runId)}/seen?seen=${seen ? "1" : "0"}`,
    {
      method: "POST",
    }
  );
}

export async function updateRunTitle(
  runId: string,
  title: string
): Promise<{
  ok: boolean;
  message: string;
  receipt: RunReceipt;
  state: AppStateResponse;
}> {
  return request(`/api/runs/${encodeURIComponent(runId)}`, {
    method: "PATCH",
    body: JSON.stringify({ title }),
  });
}

export async function updateRunLabels(
  runId: string,
  payload: {
    labels?: Record<string, string[]>;
    specs?: string[];
  }
): Promise<{
  ok: boolean;
  message: string;
  receipt: RunReceipt;
  state: AppStateResponse;
}> {
  return request(`/api/runs/${encodeURIComponent(runId)}/labels`, {
    method: "PATCH",
    body: JSON.stringify(payload),
  });
}

export async function cleanRuns(payload: {
  ids?: string[];
  all?: boolean;
  force?: boolean;
  filter?: string[];
}): Promise<{ ok: boolean; message: string; state: AppStateResponse }> {
  return request(`/api/clean`, {
    method: "POST",
    body: JSON.stringify(payload),
  });
}

export async function triggerTick(payload?: {
  model?: string;
}): Promise<{ ok: boolean; message: string; state: AppStateResponse }> {
  return request(`/api/tick`, {
    method: "POST",
    body: JSON.stringify(payload ?? {}),
  });
}

export async function createWorktree(payload?: {
  name?: string;
}): Promise<{ ok: boolean; message: string; state: AppStateResponse }> {
  return request(`/api/worktrees`, {
    method: "POST",
    body: JSON.stringify(payload ?? {}),
  });
}

export async function releaseWorktree(
  name: string,
  payload?: { force?: boolean; keep_branch?: boolean; no_tick?: boolean }
): Promise<{ ok: boolean; message: string; state: AppStateResponse }> {
  return request(`/api/worktrees/${encodeURIComponent(name)}/release`, {
    method: "POST",
    body: JSON.stringify(payload ?? {}),
  });
}

export async function setMainWorktreePool(
  enabled: boolean
): Promise<{ ok: boolean; message: string; state: AppStateResponse }> {
  return request(`/api/worktrees/main-pool`, {
    method: "POST",
    body: JSON.stringify({ enabled }),
  });
}

