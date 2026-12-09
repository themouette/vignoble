export type RunStatus =
  | "running"
  | "paused"
  | "completed"
  | "no_changes"
  | "dirty"
  | "failed"
  | "crashed"
  | "cancelled";

export interface ProfileView {
  name: string;
  model: string | null;
  has_run: boolean;
  has_resume: boolean;
}

export interface ConfigView {
  default_profile: string | null;
  default_model: string | null;
  branch_template: string;
  base: string | null;
  use_main_worktree?: boolean;
  profiles: ProfileView[];
  tmux_available: boolean;
}

export interface QueuedTask {
  schema_version: number;
  task_id: string;
  created_at: string;
  title?: string | null;
  prompt: string;
  branch: string | null;
  base: string | null;
  profile: string | null;
  model: string | null;
  continue_from?: string | null;
  labels: Record<string, string[]>;
  hold: boolean;
  paused_stash_sha?: string | null;
  paused_from_run?: string | null;
  last_error?: string | null;
  blocked_reason?: string | null;
  effective_profile: string | null;
  effective_model: string | null;
}

export type TurnKind = "run" | "interactive" | "send" | "resume";

export interface RunTurn {
  turn_id: string;
  task_id: string;
  kind: TurnKind;
  cep: string;
  parcelle?: string | null;
  host_key?: string | null;
  repo_key?: string | null;
  model?: string | null;
  prompt_file: string;
  log_path: string;
  start_sha: string;
  end_sha: string | null;
  started_at: string;
  finished_at: string | null;
  exit_code: number | null;
  status: RunStatus;
  summary: string | null;
}

export interface RunReceipt {
  schema_version: number;
  run_id: string;
  task_id: string;
  title?: string | null;
  cep: string;
  branch: string;
  base: string | null;
  start_sha: string;
  end_sha: string | null;
  profile: string;
  model: string | null;
  prompt_file: string;
  log_path: string;
  session_path: string;
  session_id: string;
  tmux_session: string;
  pid: number | null;
  started_at: string;
  finished_at: string | null;
  exit_code: number | null;
  status: RunStatus;
  summary: string | null;
  seen: boolean;
  labels: Record<string, string[]>;
  continue_from?: string | null;
  pr_urls?: string[];
  pause_requested?: boolean;
  paused_stash_sha?: string | null;
  turns?: RunTurn[];
}

export interface RunView extends RunReceipt {
  pr_urls?: string[];
  marker: string | null;
  elapsed_secs: number | null;
  duration_label: string;
  prompt_preview: string | null;
  cep_held: boolean;
  attached: boolean;
  turn_count?: number;
  pending_task?: QueuedTask | null;
}

export type ActiveRunView = RunView;

export interface WorktreeView {
  short_name: string;
  path: string;
  head_sha: string;
  branch: string | null;
  sync_status: string | null;
  is_detached: boolean;
  is_main: boolean;
  is_current: boolean;
  locked: string | null;
  marker: string | null;
  marker_pid?: number | null;
  dirty: boolean;
  attached: boolean;
}

export interface ParcelleEntry {
  id: string;
  name: string;
  host: string | null;
  path: string;
  host_key: string;
  repo_key: string;
  repo_key_is_dirname_fallback: boolean;
  is_current: boolean;
  planted: boolean;
  is_remote: boolean;
  version: string | null;
  api_version: number | null;
  version_drift: string | null;
}

export interface ParcellesResponse {
  parcelles: ParcelleEntry[];
  default_parcelle: string | null;
  version: string;
  api_version: number;
}

export type HostReachability = "reachable" | "unreachable" | "unknown";

export interface ParcelleHostObservation {
  reachability: "reachable" | "unreachable";
  version?: string | null;
  versionDrift?: string | null;
  error?: string | null;
  seq?: number;
}

export interface HostSummary {
  hostKey: string;
  hosts: string[];
  isLocal: boolean;
  parcelleIds: string[];
  version: string | null;
  versionDrift: string | null;
  reachability: HostReachability;
  error: string | null;
}

export interface HostUpdateResponse {
  ok: boolean;
  host_key: string;
  host: string;
  parcelles: string[];
  version?: string | null;
  output?: string;
  message: string;
}

export interface HostUpdateState {
  updating: boolean;
  result?: "success" | "error";
  message?: string | null;
}

export interface AppStateResponse {
  repo_name: string;
  main_repo_root: string;
  version: string;
  api_version?: number;
  version_drift?: string | null;
  config: ConfigView;
  queued: QueuedTask[];
  active: RunView[];
  recent: RunView[];
  worktrees: WorktreeView[];
}

export interface CommitEntry {
  sha: string;
  short_sha: string;
  subject: string;
  author: string;
  relative_time: string;
}

export type ResumeBranchAction =
  | "recreate"
  | "detach"
  | "detach_holder"
  | "new_branch";

export interface TurnDetailView {
  index: number;
  turn: RunTurn;
  duration_label: string;
  prompt: string;
  log: string;
  commits: CommitEntry[];
  diff_stat: string;
  diff: string;
}

export interface RunDetailResponse {
  receipt: RunReceipt;
  marker: string | null;
  elapsed_secs: number | null;
  duration_label: string;
  prompt: string;
  log: string;
  commits: CommitEntry[];
  diff_stat: string;
  diff: string;
  worktree_status: string;
  cep_held: boolean;
  attached: boolean;
  can_resume: boolean;
  branch_exists: boolean;
  branch_checked_out_in: string | null;
  branch_holder_can_detach?: boolean;
  resume_cli_command: string;
  turns?: TurnDetailView[];
  pending_task?: QueuedTask | null;
}

export type SelectionTarget =
  | { kind: "task"; id: string }
  | { kind: "run"; id: string };
