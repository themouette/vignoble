import React, {
  useCallback,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
} from "react";
import {
  cancelRun,
  cleanRuns,
  createWorktree,
  deleteTask,
  editTask,
  enqueueTask,
  fetchAppState,
  fetchParcelles,
  fetchRunDetail,
  holdRun,
  holdTask,
  plantCurrentParcelle,
  releaseWorktree,
  resumeRun,
  runTaskNow,
  setActiveParcelleId,
  setMainWorktreePool,
  setRunSeen,
  triggerTick,
  unholdTask,
  updateHost,
  updateRunLabels,
  updateRunTitle,
  updateTaskLabels,
} from "./api";
import { HostPanel } from "./HostPanel";
import { ParcellePicker } from "./ParcellePicker";
import type {
  AppStateResponse,
  HostSummary,
  HostUpdateState,
  ParcelleEntry,
  ParcelleHostObservation,
  QueuedTask,
  ResumeBranchAction,
  RunDetailResponse,
  RunReceipt,
  RunStatus,
  RunTurn,
  RunView,
  SelectionTarget,
  TurnDetailView,
  WorktreeView,
} from "./types";

function statusMeta(status: RunStatus): {
  badge: string;
  label: string;
  tone: string;
} {
  switch (status) {
    case "running":
      return { badge: "🤖", label: "running", tone: "cyan" };
    case "paused":
      return { badge: "⏸", label: "paused", tone: "yellow" };
    case "completed":
      return { badge: "✔", label: "completed", tone: "green" };
    case "no_changes":
      return { badge: "💬", label: "no_changes", tone: "yellow" };
    case "dirty":
      return { badge: "⚠️", label: "dirty", tone: "orange" };
    case "crashed":
      return { badge: "⚠️", label: "crashed", tone: "orange" };
    case "failed":
      return { badge: "✖", label: "failed", tone: "red" };
    case "cancelled":
      return { badge: "✖", label: "cancelled", tone: "red" };
  }
}

function shortSha(sha: string | null | undefined): string {
  if (!sha) return "-";
  return sha.slice(0, 7);
}

function parseWorktreeLockRunId(locked: string): {
  prefix: string;
  runId: string;
  suffix: string;
} | null {
  const match = locked.match(
    /^(saisonnier:(?:resume:)?)([A-Za-z0-9_-]+)(\s.*)?$/
  );
  if (!match) return null;
  return {
    prefix: match[1],
    runId: match[2],
    suffix: match[3] ?? "",
  };
}

function parsePrEntries(
  prUrls: string[] | undefined | null
): { url: string; number: string }[] {
  if (!prUrls || prUrls.length === 0) return [];
  const seen = new Set<string>();
  const out: { url: string; number: string }[] = [];
  for (const raw of prUrls) {
    const trimmed = String(raw ?? "").trim();
    if (!trimmed) continue;
    const match = trimmed.match(
      /^https:\/\/(?:www\.)?github\.com\/([^/\s]+)\/([^/\s]+)\/pulls?\/([1-9]\d*)/i
    );
    if (!match) continue;
    const owner = match[1];
    const repo = match[2].replace(/\.git$/i, "");
    const number = match[3];
    const canonical = `https://github.com/${owner}/${repo}/pull/${number}`;
    const key = canonical.toLowerCase();
    if (!seen.has(key)) {
      seen.add(key);
      out.push({ url: canonical, number });
    }
  }
  return out;
}

function GitHubMarkIcon(): React.ReactElement {
  return (
    <svg
      className="github-mark-icon"
      viewBox="0 0 16 16"
      width="12"
      height="12"
      fill="currentColor"
      aria-hidden="true"
    >
      <path d="M8 0C3.58 0 0 3.58 0 8c0 3.54 2.29 6.53 5.47 7.59.4.07.55-.17.55-.38 0-.19-.01-.82-.01-1.49-2.01.37-2.53-.49-2.69-.94-.09-.23-.48-.94-.82-1.13-.28-.15-.68-.52-.01-.53.63-.01 1.08.58 1.23.82.72 1.21 1.87.87 2.33.66.07-.52.28-.87.51-1.07-1.78-.2-3.64-.89-3.64-3.95 0-.87.31-1.59.82-2.15-.08-.2-.36-1.02.08-2.12 0 0 .67-.21 2.2.82.64-.18 1.32-.27 2-.27.68 0 1.36.09 2 .27 1.53-1.04 2.2-.82 2.2-.82.44 1.1.16 1.92.08 2.12.51.56.82 1.27.82 2.15 0 3.07-1.87 3.75-3.65 3.95.29.25.54.73.54 1.48 0 1.07-.01 1.93-.01 2.2 0 .21.15.46.55.38A8.013 8.013 0 0016 8c0-4.42-3.58-8-8-8z" />
    </svg>
  );
}

const PLANT_PARCELLE_TOOLTIP =
  "Enroll this parcelle (repository + machine) so you can see its status from anywhere on this host.";

function PrTagPill({
  prUrl,
  number,
  onCopy,
}: {
  prUrl: string;
  number: string;
  onCopy: (text: string, label: string) => void;
}): React.ReactElement {
  const [open, setOpen] = useState<boolean>(false);
  const closeTimerRef = useRef<number | null>(null);

  const clearCloseTimer = useCallback(() => {
    if (closeTimerRef.current !== null) {
      window.clearTimeout(closeTimerRef.current);
      closeTimerRef.current = null;
    }
  }, []);

  const handleOpen = useCallback(() => {
    clearCloseTimer();
    setOpen(true);
  }, [clearCloseTimer]);

  const handleDelayedClose = useCallback(() => {
    clearCloseTimer();
    closeTimerRef.current = window.setTimeout(() => {
      closeTimerRef.current = null;
      setOpen(false);
    }, 250);
  }, [clearCloseTimer]);

  useEffect(() => {
    return () => {
      if (closeTimerRef.current !== null) {
        window.clearTimeout(closeTimerRef.current);
      }
    };
  }, []);

  return (
    <span
      className={`pr-tag-wrapper ${open ? "pr-tag-wrapper-open" : ""}`}
      onMouseEnter={handleOpen}
      onMouseLeave={handleDelayedClose}
      onFocus={handleOpen}
      onBlur={(e) => {
        if (!e.currentTarget.contains(e.relatedTarget as Node | null)) {
          handleDelayedClose();
        }
      }}
      onClick={(e) => e.stopPropagation()}
      onKeyDown={(e) => e.stopPropagation()}
    >
      <a
        href={prUrl}
        target="_blank"
        rel="noreferrer"
        className="pr-tag pr-tag-interactive"
        title={`Open PR #${number} (${prUrl})`}
      >
        <GitHubMarkIcon />
        <span>#{number}</span>
      </a>
      <div
        className="pr-tag-popover"
        role="tooltip"
        onMouseEnter={handleOpen}
        onMouseLeave={handleDelayedClose}
      >
        <a
          href={prUrl}
          target="_blank"
          rel="noreferrer"
          className="pr-popover-link"
        >
          {prUrl}
        </a>
        <button
          type="button"
          className="btn btn-xs btn-secondary pr-popover-copy"
          onClick={(e) => {
            e.stopPropagation();
            onCopy(prUrl, "PR URL");
          }}
        >
          Copy
        </button>
      </div>
    </span>
  );
}

function splitUrlTrailingPunctuation(rawUrl: string): {
  url: string;
  trailing: string;
} {
  let url = rawUrl;
  let trailing = "";
  while (url.length > 0) {
    const last = url[url.length - 1];
    if (/[.,;:!?]/.test(last)) {
      url = url.slice(0, -1);
      trailing = last + trailing;
      continue;
    }
    if (last === ")") {
      const openCount = (url.match(/\(/g) ?? []).length;
      const closeCount = (url.match(/\)/g) ?? []).length;
      if (closeCount > openCount) {
        url = url.slice(0, -1);
        trailing = last + trailing;
        continue;
      }
    }
    break;
  }
  return { url, trailing };
}

function renderLinkedText(text: string): React.ReactNode {
  if (!text) return text;
  const linkPattern =
    /\[([^\]\n]+)\]\((https?:\/\/[^\s<>)\]]+)\)|(https?:\/\/[^\s<>[\]"'`]+)/g;
  const nodes: React.ReactNode[] = [];
  let lastIndex = 0;
  let match: RegExpExecArray | null;
  let keyIdx = 0;

  while ((match = linkPattern.exec(text)) !== null) {
    if (match.index > lastIndex) {
      nodes.push(text.slice(lastIndex, match.index));
    }

    if (match[1] !== undefined && match[2] !== undefined) {
      const label = match[1];
      const href = match[2];
      nodes.push(
        <a
          key={`link-${keyIdx++}`}
          href={href}
          target="_blank"
          rel="noreferrer"
          className="inline-link"
          title={href}
        >
          {label}
        </a>
      );
    } else if (match[3] !== undefined) {
      const { url, trailing } = splitUrlTrailingPunctuation(match[3]);
      if (url) {
        nodes.push(
          <a
            key={`link-${keyIdx++}`}
            href={url}
            target="_blank"
            rel="noreferrer"
            className="inline-link"
          >
            {url}
          </a>
        );
      }
      if (trailing) {
        nodes.push(trailing);
      }
    }

    lastIndex = linkPattern.lastIndex;
  }

  if (nodes.length === 0) {
    return text;
  }
  if (lastIndex < text.length) {
    nodes.push(text.slice(lastIndex));
  }
  return nodes;
}

function firstLine(text: string, maxLen = 85): string {
  const line =
    text
      .split("\n")
      .map((l) => l.trim())
      .find((l) => l.length > 0) ?? "";
  if (line.length <= maxLen) return line;
  return line.slice(0, maxLen) + "…";
}

type LogSegment =
  | { kind: "text"; text: string }
  | {
      kind: "subagent";
      id: string;
      header: string;
      body: string;
      stepCount: number;
      isTrailing: boolean;
    };

function parseLogSegments(log: string): LogSegment[] {
  if (!log) return [];
  const lines = log.split("\n");
  const segments: LogSegment[] = [];
  let textLines: string[] = [];
  let subagentIndex = 0;

  const flushText = () => {
    if (textLines.length > 0) {
      segments.push({ kind: "text", text: textLines.join("\n") + "\n" });
      textLines = [];
    }
  };

  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    if (/^\[subagent(?::[^\]]+)?\]/.test(line)) {
      const childLines: string[] = [];
      let j = i + 1;
      while (j < lines.length) {
        if (lines[j].startsWith("  ")) {
          childLines.push(lines[j].slice(2));
          j += 1;
          continue;
        }
        if (lines[j].trim() === "") {
          let k = j + 1;
          while (k < lines.length && lines[k].trim() === "") {
            k += 1;
          }
          if (k < lines.length && lines[k].startsWith("  ")) {
            while (j < k) {
              childLines.push("");
              j += 1;
            }
            continue;
          }
        }
        break;
      }

      if (childLines.length > 0) {
        flushText();
        const toolSteps = childLines.filter((l) =>
          /^\[[A-Za-z0-9_.:-]+\]/.test(l)
        ).length;
        const stepCount =
          toolSteps > 0
            ? toolSteps
            : childLines.filter((l) => l.trim().length > 0).length;
        const isTrailing = lines
          .slice(j)
          .every((rem) => rem.trim().length === 0);
        segments.push({
          kind: "subagent",
          id: `subagent-${subagentIndex++}-${line}`,
          header: line,
          body: childLines.join("\n"),
          stepCount,
          isTrailing,
        });
        i = j;
        continue;
      }
    }

    if (i === lines.length - 1 && line === "") {
      i += 1;
      continue;
    }
    textLines.push(line);
    i += 1;
  }

  flushText();
  return segments;
}

function renderPendingFollowupBadge(
  pendingTask: QueuedTask | null | undefined
) {
  if (!pendingTask) return null;
  if (pendingTask.last_error) {
    return (
      <span
        className="status-badge followup-badge badge-red"
        title={pendingTask.last_error}
      >
        ⚠ Follow-up needs fix
      </span>
    );
  }
  if (pendingTask.hold) {
    return (
      <span className="status-badge followup-badge badge-orange">
        ⏸ Follow-up held
      </span>
    );
  }
  if (pendingTask.blocked_reason) {
    return (
      <span
        className="status-badge followup-badge badge-orange"
        title={pendingTask.blocked_reason}
      >
        ⏳ branch in use
      </span>
    );
  }
  return (
    <span className="status-badge followup-badge badge-yellow">
      • Follow-up queued
    </span>
  );
}

function formatParcelleCliCommand(
  command: string,
  activeParcelle: ParcelleEntry | null
): string {
  if (!activeParcelle || activeParcelle.is_current) {
    return command;
  }
  const flag = `-P ${activeParcelle.id}`;
  if (command.includes(flag)) {
    return command;
  }
  return `${command} ${flag}`;
}

function normalizeLabelValues(
  rawVal: string[] | string | undefined | null
): string[] {
  if (!rawVal) return [];
  const parts = Array.isArray(rawVal) ? rawVal : rawVal.split(",");
  const out: string[] = [];
  for (const p of parts) {
    for (const sub of String(p)
      .split(",")
      .map((s) => s.trim())
      .filter((s) => s.length > 0)) {
      if (!out.includes(sub)) {
        out.push(sub);
      }
    }
  }
  return out;
}

function sortedLabelEntries(
  labels: Record<string, string[]> | undefined | null
): [string, string][] {
  if (!labels) return [];
  const entries: [string, string][] = [];
  for (const [k, rawVal] of Object.entries(labels).sort(([a], [b]) =>
    a.localeCompare(b)
  )) {
    for (const v of normalizeLabelValues(rawVal)) {
      entries.push([k, v]);
    }
  }
  return entries;
}

function compareLabelKeys(a: string, b: string): number {
  if (a === "feature" && b !== "feature") return -1;
  if (b === "feature" && a !== "feature") return 1;
  return a.localeCompare(b);
}

function addLabelsToCatalog(
  byKey: Map<string, Set<string>>,
  labels: Record<string, string[]> | undefined | null
): void {
  if (!labels) return;
  for (const [rawKey, rawVal] of Object.entries(labels)) {
    const key = rawKey.trim();
    if (!key) continue;
    let bucket = byKey.get(key);
    if (!bucket) {
      bucket = new Set<string>();
      byKey.set(key, bucket);
    }
    for (const val of normalizeLabelValues(rawVal)) {
      bucket.add(val);
    }
  }
}

function finalizeLabelCatalog(
  byKey: Map<string, Set<string>>
): Record<string, string[]> {
  const out: Record<string, string[]> = {};
  const sortedKeys = Array.from(byKey.keys()).sort(compareLabelKeys);
  for (const key of sortedKeys) {
    out[key] = Array.from(byKey.get(key) ?? []).sort((a, b) =>
      a.localeCompare(b)
    );
  }
  return out;
}

function collectExistingLabels(
  state: AppStateResponse | null | undefined,
  extraLabels?: Record<string, string[]> | null
): Record<string, string[]> {
  const byKey = new Map<string, Set<string>>();
  for (const t of state?.queued ?? []) {
    addLabelsToCatalog(byKey, t.labels);
  }
  for (const r of state?.active ?? []) {
    addLabelsToCatalog(byKey, r.labels);
    addLabelsToCatalog(byKey, r.pending_task?.labels);
  }
  for (const r of state?.recent ?? []) {
    addLabelsToCatalog(byKey, r.labels);
    addLabelsToCatalog(byKey, r.pending_task?.labels);
  }
  addLabelsToCatalog(byKey, extraLabels);
  return finalizeLabelCatalog(byKey);
}

function mergeExistingLabels(
  base: Record<string, string[]>,
  extra?: Record<string, string[]> | null
): Record<string, string[]> {
  if (!extra || Object.keys(extra).length === 0) {
    return base;
  }
  const byKey = new Map<string, Set<string>>();
  addLabelsToCatalog(byKey, base);
  addLabelsToCatalog(byKey, extra);
  return finalizeLabelCatalog(byKey);
}

interface LabelAutocompleteSuggestion {
  id: string;
  stage: "key" | "value";
  displayKey: string;
  value?: string;
  hint?: string;
  nextInput: string;
}

interface ParsedActiveLabelSegment {
  stage: "key" | "value";
  head: string;
  leadingSpace: string;
  sign: string;
  keyQuery: string;
  rawKey: string;
  sep: string;
  valQuery: string;
  priorValues: string[];
  isMultiValueContinuation: boolean;
  isIncomplete: boolean;
}

function findLabelSeparatorIndex(text: string): number {
  const colonIdx = text.indexOf(":");
  const eqIdx = text.indexOf("=");
  if (colonIdx >= 0 && eqIdx >= 0) {
    return Math.min(colonIdx, eqIdx);
  }
  return Math.max(colonIdx, eqIdx);
}

function parseActiveLabelSegment(rawInput: string): ParsedActiveLabelSegment {
  const lastCommaIdx = rawInput.lastIndexOf(",");
  const head = lastCommaIdx >= 0 ? rawInput.slice(0, lastCommaIdx + 1) : "";
  const tail = lastCommaIdx >= 0 ? rawInput.slice(lastCommaIdx + 1) : rawInput;
  const leadingSpaceMatch = tail.match(/^\s*/);
  const leadingSpace = leadingSpaceMatch ? leadingSpaceMatch[0] : "";
  const trimmedTail = tail.slice(leadingSpace.length);

  let sign = "";
  let rest = trimmedTail;
  if (rest.startsWith("+") || rest.startsWith("-")) {
    sign = rest[0];
    rest = rest.slice(1);
  }

  const sepIdx = findLabelSeparatorIndex(rest);
  if (sepIdx >= 0) {
    const rawKey = rest.slice(0, sepIdx).trim();
    const sep = rest[sepIdx];
    const valQuery = rest.slice(sepIdx + 1).trim();
    return {
      stage: "value",
      head,
      leadingSpace,
      sign,
      keyQuery: "",
      rawKey,
      sep,
      valQuery,
      priorValues: [],
      isMultiValueContinuation: false,
      isIncomplete: !rawKey || valQuery.length === 0,
    };
  }

  if (lastCommaIdx >= 0 && leadingSpace === "" && sign === "") {
    const rawParts = rawInput.slice(0, lastCommaIdx).split(",");
    for (let i = rawParts.length - 1; i >= 0; i -= 1) {
      const part = rawParts[i].trim();
      const partStartsSpec =
        part.startsWith("+") ||
        part.startsWith("-") ||
        part.includes(":") ||
        part.includes("=");
      if (!partStartsSpec) {
        continue;
      }
      let partSign = "";
      let partRest = part;
      if (partRest.startsWith("+") || partRest.startsWith("-")) {
        partSign = partRest[0];
        partRest = partRest.slice(1);
      }
      const partSepIdx = findLabelSeparatorIndex(partRest);
      if (partSepIdx >= 0) {
        const rawKey = partRest.slice(0, partSepIdx).trim();
        const sep = partRest[partSepIdx];
        const firstVal = partRest.slice(partSepIdx + 1).trim();
        const priorValues = [
          firstVal,
          ...rawParts.slice(i + 1).map((p) => p.trim()),
        ].filter((v) => v.length > 0);
        const valQuery = rest.trim();
        return {
          stage: "value",
          head,
          leadingSpace: "",
          sign: partSign,
          keyQuery: "",
          rawKey,
          sep,
          valQuery,
          priorValues,
          isMultiValueContinuation: true,
          isIncomplete: !rawKey || valQuery.length === 0,
        };
      }
      break;
    }
  }

  const keyQuery = rest.trim();
  const isRemovalKeyOnly = sign === "-" && keyQuery.length > 0;
  return {
    stage: "key",
    head,
    leadingSpace,
    sign,
    keyQuery,
    rawKey: "",
    sep: ":",
    valQuery: "",
    priorValues: [],
    isMultiValueContinuation: false,
    isIncomplete: !isRemovalKeyOnly,
  };
}

function getLabelAutocompleteSuggestions(
  rawInput: string,
  existingLabels: Record<string, string[]>
): LabelAutocompleteSuggestion[] {
  const parsed = parseActiveLabelSegment(rawInput);

  if (parsed.stage === "key") {
    const keyQuery = parsed.keyQuery.toLowerCase();
    const matchedKeys = Object.keys(existingLabels)
      .filter((k) => !keyQuery || k.toLowerCase().includes(keyQuery))
      .sort((a, b) => {
        if (keyQuery) {
          const aPrefix = a.toLowerCase().startsWith(keyQuery);
          const bPrefix = b.toLowerCase().startsWith(keyQuery);
          if (aPrefix !== bPrefix) return aPrefix ? -1 : 1;
        }
        return compareLabelKeys(a, b);
      });

    return matchedKeys.map((key) => {
      const vals = existingLabels[key] ?? [];
      return {
        id: `key:${parsed.sign}${key}`,
        stage: "key",
        displayKey: `${parsed.sign}${key}:`,
        hint: vals.length > 0 ? vals.join(", ") : undefined,
        nextInput: `${parsed.head}${parsed.leadingSpace}${parsed.sign}${key}:`,
      };
    });
  }

  if (!parsed.rawKey) return [];
  const valQueryLower = parsed.valQuery.toLowerCase();
  const priorSet = new Set(parsed.priorValues.map((v) => v.toLowerCase()));

  const canonicalKey =
    parsed.rawKey in existingLabels
      ? parsed.rawKey
      : Object.keys(existingLabels).find(
          (k) => k.toLowerCase() === parsed.rawKey.toLowerCase()
        ) ?? parsed.rawKey;
  const values = existingLabels[canonicalKey] ?? [];

  const matchedValues = values
    .filter(
      (v) =>
        !priorSet.has(v.toLowerCase()) &&
        (!valQueryLower || v.toLowerCase().includes(valQueryLower))
    )
    .sort((a, b) => {
      if (valQueryLower) {
        const aPrefix = a.toLowerCase().startsWith(valQueryLower);
        const bPrefix = b.toLowerCase().startsWith(valQueryLower);
        if (aPrefix !== bPrefix) return aPrefix ? -1 : 1;
      }
      return a.localeCompare(b);
    });

  const suggestions: LabelAutocompleteSuggestion[] = matchedValues.map(
    (val) => ({
      id: `val:${parsed.sign}${canonicalKey}${parsed.sep}${val}`,
      stage: "value",
      displayKey: `${parsed.sign}${canonicalKey}${parsed.sep}`,
      value: val,
      nextInput: parsed.isMultiValueContinuation
        ? `${parsed.head}${val}`
        : `${parsed.head}${parsed.leadingSpace}${parsed.sign}${canonicalKey}${parsed.sep}${val}`,
    })
  );

  if (
    suggestions.length === 1 &&
    suggestions[0].nextInput.trim() === rawInput.trim()
  ) {
    return [];
  }

  return suggestions;
}

function applyLabelSpecsClient(
  current: Record<string, string[]>,
  rawInput: string
): { next: Record<string, string[]>; specs: string[]; error?: string } {
  const rawParts = rawInput.split(",").map((s) => s.trim());
  if (rawParts.every((s) => s.length === 0)) {
    return { next: { ...current }, specs: [] };
  }
  if (rawParts.some((s) => s.length === 0)) {
    return {
      next: current,
      specs: [],
      error: `Invalid label spec '${rawInput}': label value cannot be empty`,
    };
  }

  const tokens: string[] = [];
  for (const part of rawParts) {
    const startsNewSpec =
      part.startsWith("+") ||
      part.startsWith("-") ||
      part.includes(":") ||
      part.includes("=");
    const prev = tokens[tokens.length - 1];
    const prevHasSep =
      prev !== undefined && (prev.includes(":") || prev.includes("="));
    if (!startsNewSpec && prevHasSep) {
      tokens[tokens.length - 1] = `${prev},${part}`;
    } else {
      tokens.push(part);
    }
  }

  const next: Record<string, string[]> = {};
  for (const [k, v] of Object.entries(current)) {
    const vals = normalizeLabelValues(v);
    if (vals.length > 0) {
      next[k] = vals;
    }
  }
  const specs: string[] = [];

  for (const raw of tokens) {
    let isRemove = false;
    let rest = raw;
    if (rest.startsWith("-")) {
      isRemove = true;
      rest = rest.slice(1);
    } else if (rest.startsWith("+")) {
      rest = rest.slice(1);
    }

    const colonIdx = rest.indexOf(":");
    const eqIdx = rest.indexOf("=");
    let sepIdx = -1;
    if (colonIdx >= 0 && eqIdx >= 0) {
      sepIdx = Math.min(colonIdx, eqIdx);
    } else {
      sepIdx = Math.max(colonIdx, eqIdx);
    }

    if (sepIdx >= 0) {
      const key = rest.slice(0, sepIdx).trim();
      const rawValues = rest.slice(sepIdx + 1).trim();
      if (
        !key ||
        key.startsWith("+") ||
        key.startsWith("-") ||
        /[\s:=,]/.test(key)
      ) {
        return {
          next: current,
          specs: [],
          error: `Invalid label key '${key}' in '${raw}'`,
        };
      }
      if (!rawValues) {
        return {
          next: current,
          specs: [],
          error: `Invalid label value '' in '${raw}'`,
        };
      }
      const uniqueValues: string[] = [];
      for (const part of rawValues.split(",")) {
        const value = part.trim();
        if (!value || /[\s,]/.test(value)) {
          return {
            next: current,
            specs: [],
            error: `Invalid label value '${value}' in '${raw}'`,
          };
        }
        if (!uniqueValues.includes(value)) {
          uniqueValues.push(value);
        }
      }
      const existingValues = [...normalizeLabelValues(next[key])];
      if (isRemove) {
        const remaining = existingValues.filter(
          (v) => !uniqueValues.includes(v)
        );
        if (remaining.length === 0) {
          delete next[key];
        } else {
          next[key] = remaining;
        }
        specs.push(`-${key}:${uniqueValues.join(",")}`);
      } else {
        for (const value of uniqueValues) {
          if (!existingValues.includes(value)) {
            existingValues.push(value);
          }
        }
        next[key] = existingValues;
        specs.push(`${key}:${uniqueValues.join(",")}`);
      }
    } else if (isRemove) {
      const key = rest.trim();
      if (
        !key ||
        key.startsWith("+") ||
        key.startsWith("-") ||
        /[\s:=,]/.test(key)
      ) {
        return {
          next: current,
          specs: [],
          error: `Invalid label key '${key}' in '${raw}'`,
        };
      }
      delete next[key];
      specs.push(`-${key}`);
    } else {
      return {
        next: current,
        specs: [],
        error: `Invalid label '${raw}': expected 'key:value' or 'key=value'`,
      };
    }
  }

  return { next, specs };
}

function matchesSearchAndLabels(
  textFields: (string | null | undefined)[],
  labels: Record<string, string[]> | undefined | null,
  rawQuery: string
): boolean {
  const q = rawQuery.trim().toLowerCase();
  if (!q) return true;

  const entries = sortedLabelEntries(labels);
  const tokens = q.split(/\s+/).filter((t) => t.length > 0);

  return tokens.every((tok) => {
    if (tok.startsWith("-") && tok.length > 1) {
      const rest = tok.slice(1);
      const colonIdx = rest.indexOf(":");
      const eqIdx = rest.indexOf("=");
      const sepIdx =
        colonIdx >= 0 && eqIdx >= 0
          ? Math.min(colonIdx, eqIdx)
          : Math.max(colonIdx, eqIdx);
      if (sepIdx > 0) {
        const k = rest.slice(0, sepIdx);
        const vals = rest
          .slice(sepIdx + 1)
          .split(",")
          .map((s) => s.trim())
          .filter((s) => s.length > 0);
        return !entries.some(
          ([lk, lv]) =>
            lk.toLowerCase() === k && vals.includes(lv.toLowerCase())
        );
      }
      return !entries.some(([lk]) => lk.toLowerCase() === rest);
    }

    const cleanTok =
      tok.startsWith("+") && tok.length > 1 ? tok.slice(1) : tok;

    const colonIdx = cleanTok.indexOf(":");
    const eqIdx = cleanTok.indexOf("=");
    const sepIdx =
      colonIdx >= 0 && eqIdx >= 0
        ? Math.min(colonIdx, eqIdx)
        : Math.max(colonIdx, eqIdx);
    if (sepIdx > 0) {
      const k = cleanTok.slice(0, sepIdx);
      const vals = cleanTok
        .slice(sepIdx + 1)
        .split(",")
        .map((s) => s.trim())
        .filter((s) => s.length > 0);
      if (vals.length > 1) {
        return entries.some(
          ([lk, lv]) =>
            lk.toLowerCase() === k && vals.includes(lv.toLowerCase())
        );
      }
    }

    const textMatch = textFields.some((f) =>
      (f ?? "").toLowerCase().includes(cleanTok)
    );
    if (textMatch) return true;

    return entries.some(([k, v]) => {
      const kl = k.toLowerCase();
      const vl = v.toLowerCase();
      return (
        kl.includes(cleanTok) ||
        vl.includes(cleanTok) ||
        `${kl}:${vl}`.includes(cleanTok) ||
        `${kl}=${vl}`.includes(cleanTok)
      );
    });
  });
}

export function App(): React.ReactElement {
  const [parcelles, setParcelles] = useState<ParcelleEntry[]>([]);
  const [parcellesLoaded, setParcellesLoaded] = useState<boolean>(false);
  const parcellesLoadedRef = useRef<boolean>(false);
  const [serverVersion, setServerVersion] = useState<string>("");
  const [selectedParcelleId, setSelectedParcelleId] = useState<string | null>(
    () => {
      const raw = new URLSearchParams(window.location.search).get("parcelle");
      const initial = raw ? raw.trim() || null : null;
      setActiveParcelleId(initial);
      return initial;
    }
  );
  const selectedParcelleIdRef = useRef<string | null>(selectedParcelleId);
  selectedParcelleIdRef.current = selectedParcelleId;
  const loadStateInFlightParcelleRef = useRef<string | null>(null);
  const loadStatePendingRef = useRef(false);
  const loadStateSeqRef = useRef(0);
  const loadParcellesInFlightRef = useRef(false);
  const refreshDetailInFlightRef = useRef<string | null>(null);

  const [state, setState] = useState<AppStateResponse | null>(null);
  const stateRef = useRef<AppStateResponse | null>(null);
  stateRef.current = state;
  const [hostObservations, setHostObservations] = useState<
    Record<string, ParcelleHostObservation>
  >({});
  const [hostUpdates, setHostUpdates] = useState<
    Record<string, HostUpdateState>
  >({});
  const hostObservationSeqRef = useRef(0);
  const [loading, setLoading] = useState<boolean>(true);
  const [error, setError] = useState<string | null>(null);
  const [toast, setToast] = useState<{
    message: string;
    tone: "success" | "error" | "info";
  } | null>(null);

  const [selection, setSelection] = useState<SelectionTarget | null>(null);
  const [mobilePane, setMobilePane] = useState<"list" | "detail">(() => {
    const params = new URLSearchParams(window.location.search);
    return params.get("run") || params.get("task") ? "detail" : "list";
  });
  const [runDetail, setRunDetail] = useState<RunDetailResponse | null>(null);
  const [detailLoading, setDetailLoading] = useState<boolean>(false);
  const selectedRunIdRef = useRef<string | null>(null);
  selectedRunIdRef.current = selection?.kind === "run" ? selection.id : null;

  const [searchQuery, setSearchQuery] = useState<string>("");
  const [statusFilter, setStatusFilter] = useState<string>("all");
  const [userGroupBy, setUserGroupBy] = useState<string | null>(null);
  const [collapsedGroups, setCollapsedGroups] = useState<
    Record<string, boolean>
  >({});
  const [showEnqueueModal, setShowEnqueueModal] = useState<boolean>(false);
  const [enqueueInitialLabels, setEnqueueInitialLabels] = useState<
    Record<string, string[]>
  >({});
  const [showWorktreeDrawer, setShowWorktreeDrawer] = useState<boolean>(false);
  const [busyAction, setBusyAction] = useState<string | null>(null);

  const notify = useCallback(
    (message: string, tone: "success" | "error" | "info" = "success") => {
      setToast({ message, tone });
    },
    []
  );

  useEffect(() => {
    if (!toast) return;
    const timer = window.setTimeout(() => setToast(null), 4500);
    return () => window.clearTimeout(timer);
  }, [toast]);

  const loadState = useCallback(async (options?: { force?: boolean }) => {
    const targetId = selectedParcelleIdRef.current;
    if (!targetId) {
      setState(null);
      setError(null);
      if (parcellesLoadedRef.current) {
        setLoading(false);
      }
      return;
    }

    const force = options?.force ?? false;
    if (
      !force &&
      loadStateInFlightParcelleRef.current !== null &&
      loadStateInFlightParcelleRef.current === targetId
    ) {
      loadStatePendingRef.current = true;
      return;
    }

    loadStatePendingRef.current = false;
    loadStateInFlightParcelleRef.current = targetId;
    const seq = ++loadStateSeqRef.current;
    setActiveParcelleId(targetId);
    if (!stateRef.current) {
      setLoading(true);
    }

    try {
      const next = await fetchAppState(targetId);
      const obsSeq = ++hostObservationSeqRef.current;
      setHostObservations((prev) => ({
        ...prev,
        [targetId]: {
          reachability: "reachable",
          version: next.version ?? null,
          versionDrift: next.version_drift ?? null,
          error: null,
          seq: obsSeq,
        },
      }));
      if (
        seq !== loadStateSeqRef.current ||
        selectedParcelleIdRef.current !== targetId
      ) {
        return;
      }
      setState(next);
      setError(null);
    } catch (err) {
      const errMsg = err instanceof Error ? err.message : String(err);
      const obsSeq = ++hostObservationSeqRef.current;
      setHostObservations((prev) => ({
        ...prev,
        [targetId]: {
          reachability: "unreachable",
          error: errMsg,
          seq: obsSeq,
        },
      }));
      if (
        seq === loadStateSeqRef.current &&
        selectedParcelleIdRef.current === targetId
      ) {
        setError(errMsg);
      }
    } finally {
      if (seq === loadStateSeqRef.current) {
        loadStateInFlightParcelleRef.current = null;
        if (
          loadStatePendingRef.current &&
          selectedParcelleIdRef.current === targetId
        ) {
          loadStatePendingRef.current = false;
          void loadState();
        } else if (selectedParcelleIdRef.current === targetId) {
          setLoading(false);
        }
      }
    }
  }, []);

  const loadParcelles = useCallback(async () => {
    if (loadParcellesInFlightRef.current) {
      return;
    }
    loadParcellesInFlightRef.current = true;

    try {
      const parcellesResp = await fetchParcelles();
      setParcelles(parcellesResp.parcelles);
      setServerVersion(parcellesResp.version);
      parcellesLoadedRef.current = true;
      setParcellesLoaded(true);

      const currentTargetId = selectedParcelleIdRef.current;
      let resolvedId = currentTargetId;
      if (
        !resolvedId ||
        !parcellesResp.parcelles.some((p) => p.id === resolvedId)
      ) {
        const currentEntry = parcellesResp.parcelles.find((p) => p.is_current);
        resolvedId =
          currentEntry?.id ??
          parcellesResp.default_parcelle ??
          parcellesResp.parcelles[0]?.id ??
          null;
        selectedParcelleIdRef.current = resolvedId;
        setSelectedParcelleId(resolvedId);
        setActiveParcelleId(resolvedId);
      }

      if (!resolvedId) {
        loadStateSeqRef.current += 1;
        loadStateInFlightParcelleRef.current = null;
        loadStatePendingRef.current = false;
        setState(null);
        setError(null);
        setLoading(false);
        return;
      }

      if (resolvedId !== currentTargetId) {
        setState(null);
        setError(null);
        setLoading(true);
      }
    } catch (err) {
      if (!selectedParcelleIdRef.current) {
        setError(err instanceof Error ? err.message : String(err));
        setLoading(false);
      }
    } finally {
      loadParcellesInFlightRef.current = false;
    }
  }, []);

  useEffect(() => {
    void loadParcelles();
    const onFocus = () => {
      void loadParcelles();
    };
    window.addEventListener("focus", onFocus);
    return () => {
      window.removeEventListener("focus", onFocus);
    };
  }, [loadParcelles]);

  useEffect(() => {
    if (!parcellesLoaded || !selectedParcelleId) {
      return;
    }

    let cancelled = false;
    let timer: number | undefined;

    const poll = async (force: boolean) => {
      await loadState({ force });
      if (!cancelled) {
        timer = window.setTimeout(() => {
          void poll(false);
        }, 2500);
      }
    };

    void poll(true);
    return () => {
      cancelled = true;
      if (timer !== undefined) {
        window.clearTimeout(timer);
      }
    };
  }, [parcellesLoaded, selectedParcelleId, loadState]);

  useEffect(() => {
    if (!state || selection) return;
    const params = new URLSearchParams(window.location.search);
    const urlRun = params.get("run");
    const urlTask = params.get("task");
    const urlDrawer = params.get("pool");
    if (urlDrawer === "1") {
      setShowWorktreeDrawer(true);
    }
    if (urlRun) {
      setSelection({ kind: "run", id: urlRun });
      return;
    }
    if (urlTask) {
      setSelection({ kind: "task", id: urlTask });
      return;
    }
    if (state.active.length > 0) {
      setSelection({ kind: "run", id: state.active[0].run_id });
    } else if (state.queued.length > 0) {
      setSelection({ kind: "task", id: state.queued[0].task_id });
    } else if (state.recent.length > 0) {
      setSelection({ kind: "run", id: state.recent[0].run_id });
    }
  }, [state, selection]);

  const refreshRunDetail = useCallback(
    async (runId: string, markSeen: boolean) => {
      const targetParcelleId = selectedParcelleIdRef.current;
      const inFlightKey = `${targetParcelleId ?? ""}:${runId}`;
      if (refreshDetailInFlightRef.current === inFlightKey) {
        return;
      }
      refreshDetailInFlightRef.current = inFlightKey;
      try {
        const detail = await fetchRunDetail(runId, markSeen);
        if (
          selectedParcelleIdRef.current !== targetParcelleId ||
          selectedRunIdRef.current !== runId
        ) {
          return;
        }
        setRunDetail(detail);
        if (markSeen && detail.receipt.seen) {
          setState((prev) => {
            if (
              !prev ||
              !prev.recent.some((r) => r.run_id === runId && !r.seen)
            ) {
              return prev;
            }
            return {
              ...prev,
              recent: prev.recent.map((r) =>
                r.run_id === runId ? { ...r, seen: true } : r
              ),
            };
          });
        }
      } catch (err) {
        if (
          selectedParcelleIdRef.current !== targetParcelleId ||
          selectedRunIdRef.current !== runId
        ) {
          return;
        }
        notify(
          err instanceof Error ? err.message : "Failed to load run details",
          "error"
        );
      } finally {
        if (refreshDetailInFlightRef.current === inFlightKey) {
          refreshDetailInFlightRef.current = null;
        }
        if (
          selectedParcelleIdRef.current === targetParcelleId &&
          selectedRunIdRef.current === runId
        ) {
          setDetailLoading(false);
        }
      }
    },
    [notify]
  );

  useEffect(() => {
    if (!selection || selection.kind !== "run") {
      setRunDetail(null);
      setDetailLoading(false);
      return;
    }
    setRunDetail((prev) =>
      prev?.receipt.run_id === selection.id ? prev : null
    );
    setDetailLoading(true);
    const currentState = stateRef.current;
    const isUnseen = currentState
      ? currentState.recent.some((r) => r.run_id === selection.id && !r.seen)
      : true;
    void refreshRunDetail(selection.id, isUnseen);
  }, [selection, refreshRunDetail]);

  const isSelectedRunActive = Boolean(
    selection?.kind === "run" &&
      (state?.active.some((r) => r.run_id === selection.id) ||
        runDetail?.receipt.status === "running")
  );

  useEffect(() => {
    if (selection?.kind !== "run" || !isSelectedRunActive) return;
    const runId = selection.id;
    let cancelled = false;
    let timer: number | undefined;

    const scheduleNext = () => {
      if (cancelled) return;
      timer = window.setTimeout(async () => {
        await refreshRunDetail(runId, false);
        scheduleNext();
      }, 1500);
    };

    scheduleNext();
    return () => {
      cancelled = true;
      if (timer !== undefined) {
        window.clearTimeout(timer);
      }
    };
  }, [selection?.kind, selection?.id, isSelectedRunActive, refreshRunDetail]);

  const activeParcelle: ParcelleEntry | null = useMemo(
    () => parcelles.find((p) => p.id === selectedParcelleId) ?? null,
    [parcelles, selectedParcelleId]
  );

  const handleSelectParcelle = useCallback(
    (nextId: string) => {
      if (!nextId || nextId === selectedParcelleIdRef.current) return;
      selectedParcelleIdRef.current = nextId;
      setSelectedParcelleId(nextId);
      setActiveParcelleId(nextId);
      setSelection(null);
      setMobilePane("list");
      setRunDetail(null);
      setState(null);
      setError(null);
      setLoading(true);

      const params = new URLSearchParams(window.location.search);
      const nextEntry = parcelles.find((p) => p.id === nextId);
      if (nextEntry?.is_current) {
        params.delete("parcelle");
      } else {
        params.set("parcelle", nextId);
      }
      params.delete("run");
      params.delete("task");
      const nextSearch = params.toString();
      const nextUrl = `${window.location.pathname}${
        nextSearch ? `?${nextSearch}` : ""
      }${window.location.hash}`;
      window.history.replaceState(null, "", nextUrl);
    },
    [parcelles]
  );

  const handlePlantCurrentParcelle = async () => {
    setBusyAction("plant-parcelle");
    try {
      const res = await plantCurrentParcelle();
      setParcelles(res.parcelles);
      const plantedId = res.parcelle.id;
      selectedParcelleIdRef.current = plantedId;
      setSelectedParcelleId(plantedId);
      setActiveParcelleId(plantedId);
      const params = new URLSearchParams(window.location.search);
      params.delete("parcelle");
      const nextSearch = params.toString();
      const nextUrl = `${window.location.pathname}${
        nextSearch ? `?${nextSearch}` : ""
      }${window.location.hash}`;
      window.history.replaceState(null, "", nextUrl);
      notify(res.message, "success");
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setBusyAction(null);
    }
  };

  const handleUpdateHost = useCallback(
    async (host: HostSummary) => {
      if (host.isLocal) return;
      const hostKey = host.hostKey;
      setHostUpdates((prev) => ({
        ...prev,
        [hostKey]: {
          updating: true,
          result: undefined,
          message: null,
        },
      }));
      try {
        const res = await updateHost(hostKey);
        const obsSeq = ++hostObservationSeqRef.current;
        const targetParcelleIds =
          res.parcelles && res.parcelles.length > 0
            ? res.parcelles
            : host.parcelleIds;
        setHostObservations((prev) => {
          const next = { ...prev };
          for (const parcelleId of targetParcelleIds) {
            const prevObs = prev[parcelleId];
            next[parcelleId] = {
              reachability: "reachable",
              version: res.version ?? prevObs?.version ?? host.version ?? null,
              versionDrift: null,
              error: null,
              seq: obsSeq,
            };
          }
          return next;
        });
        setHostUpdates((prev) => ({
          ...prev,
          [hostKey]: {
            updating: false,
            result: "success",
            message: res.message,
          },
        }));
        notify(res.message, "success");
        const currentId = selectedParcelleIdRef.current;
        if (
          currentId &&
          (targetParcelleIds.includes(currentId) ||
            host.parcelleIds.includes(currentId))
        ) {
          void loadState({ force: true });
        }
      } catch (err) {
        const errMsg = err instanceof Error ? err.message : String(err);
        setHostUpdates((prev) => ({
          ...prev,
          [hostKey]: {
            updating: false,
            result: "error",
            message: errMsg,
          },
        }));
        notify(errMsg, "error");
      }
    },
    [loadState, notify]
  );

  const selectedTask: QueuedTask | null = useMemo(() => {
    if (!state || !selection || selection.kind !== "task") return null;
    const fromQueued = state.queued.find((t) => t.task_id === selection.id);
    if (fromQueued) return fromQueued;
    for (const r of state.active) {
      if (r.pending_task?.task_id === selection.id) return r.pending_task;
    }
    for (const r of state.recent) {
      if (r.pending_task?.task_id === selection.id) return r.pending_task;
    }
    return null;
  }, [state, selection]);

  const existingLabels = useMemo(() => collectExistingLabels(state), [state]);

  const discoveredLabelKeys = useMemo(
    () => Object.keys(existingLabels),
    [existingLabels]
  );

  const effectiveGroupBy = useMemo(() => {
    if (userGroupBy !== null) {
      return userGroupBy;
    }
    return discoveredLabelKeys.includes("feature") ? "feature" : "none";
  }, [userGroupBy, discoveredLabelKeys]);

  const groupByOptions = useMemo(() => {
    const keys = new Set<string>(discoveredLabelKeys);
    keys.add("feature");
    if (effectiveGroupBy !== "none") {
      keys.add(effectiveGroupBy);
    }
    return Array.from(keys).sort((a, b) => {
      if (a === "feature") return -1;
      if (b === "feature") return 1;
      return a.localeCompare(b);
    });
  }, [discoveredLabelKeys, effectiveGroupBy]);

  const handleFilterByLabel = useCallback((spec: string) => {
    setSearchQuery((prev) => (prev.trim() === spec ? "" : spec));
  }, []);

  const openEnqueueWithLabels = useCallback(
    (initialLabels: Record<string, string[]> = {}) => {
      setEnqueueInitialLabels(initialLabels);
      setShowEnqueueModal(true);
    },
    []
  );

  const queueIndexById = useMemo(() => {
    const map = new Map<string, number>();
    state?.queued.forEach((t, idx) => {
      map.set(t.task_id, idx + 1);
    });
    return map;
  }, [state]);

  const filteredQueued = useMemo(() => {
    if (!state) return [];
    return state.queued.filter((t) =>
      matchesSearchAndLabels(
        [
          t.task_id,
          t.title,
          t.prompt,
          t.branch,
          (t.effective_profile ?? "").toLowerCase(),
          t.effective_model,
          t.hold ? "held" : "ready",
          t.last_error ? "needs fixing" : null,
          t.last_error,
          t.blocked_reason ? "branch in use" : null,
          t.blocked_reason,
        ],
        t.labels,
        searchQuery
      )
    );
  }, [state, searchQuery]);

  const filteredActive = useMemo(() => {
    if (!state) return [];
    return state.active.filter((r) =>
      matchesSearchAndLabels(
        [
          r.run_id,
          r.title,
          r.cep,
          r.branch,
          r.prompt_preview,
          r.profile,
          r.model,
          r.pending_task?.task_id,
          r.pending_task?.title,
          r.pending_task?.prompt,
          r.pending_task ? (r.pending_task.hold ? "held" : "queued") : null,
          r.pending_task?.last_error ? "needs fixing" : null,
          r.pending_task?.last_error,
          r.pending_task?.blocked_reason ? "branch in use" : null,
          r.pending_task?.blocked_reason,
          ...(r.pr_urls ?? []),
        ],
        r.labels,
        searchQuery
      )
    );
  }, [state, searchQuery]);

  const filteredRecent = useMemo(() => {
    if (!state) return [];
    return state.recent.filter((r) => {
      if (statusFilter === "unread" && r.seen) return false;
      if (
        statusFilter !== "all" &&
        statusFilter !== "unread" &&
        r.status !== statusFilter
      ) {
        return false;
      }
      return matchesSearchAndLabels(
        [
          r.run_id,
          r.title,
          r.cep,
          r.branch,
          r.status,
          r.prompt_preview,
          r.summary,
          r.profile,
          r.model,
          r.pending_task?.task_id,
          r.pending_task?.title,
          r.pending_task?.prompt,
          r.pending_task ? (r.pending_task.hold ? "held" : "queued") : null,
          r.pending_task?.last_error ? "needs fixing" : null,
          r.pending_task?.last_error,
          r.pending_task?.blocked_reason ? "branch in use" : null,
          r.pending_task?.blocked_reason,
          ...(r.pr_urls ?? []),
        ],
        r.labels,
        searchQuery
      );
    });
  }, [state, searchQuery, statusFilter]);

  const labelGroups = useMemo(() => {
    if (effectiveGroupBy === "none") return [];
    const key = effectiveGroupBy;
    const byValue = new Map<
      string,
      {
        value: string | null;
        active: RunView[];
        queued: QueuedTask[];
        recent: RunView[];
      }
    >();

    const ensureBucket = (val: string | null) => {
      const mapKey = val !== null ? `val:${val}` : "__unlabeled__";
      let bucket = byValue.get(mapKey);
      if (!bucket) {
        bucket = { value: val, active: [], queued: [], recent: [] };
        byValue.set(mapKey, bucket);
      }
      return bucket;
    };

    for (const r of filteredActive) {
      const vals = normalizeLabelValues(r.labels?.[key]);
      if (vals.length === 0) {
        ensureBucket(null).active.push(r);
      } else {
        for (const val of vals) {
          ensureBucket(val).active.push(r);
        }
      }
    }
    for (const t of filteredQueued) {
      const vals = normalizeLabelValues(t.labels?.[key]);
      if (vals.length === 0) {
        ensureBucket(null).queued.push(t);
      } else {
        for (const val of vals) {
          ensureBucket(val).queued.push(t);
        }
      }
    }
    for (const r of filteredRecent) {
      const vals = normalizeLabelValues(r.labels?.[key]);
      if (vals.length === 0) {
        ensureBucket(null).recent.push(r);
      } else {
        for (const val of vals) {
          ensureBucket(val).recent.push(r);
        }
      }
    }

    const buckets = Array.from(byValue.values());
    buckets.sort((a, b) => {
      if (a.value === null && b.value === null) return 0;
      if (a.value === null) return 1;
      if (b.value === null) return -1;
      return a.value.localeCompare(b.value);
    });
    return buckets;
  }, [effectiveGroupBy, filteredActive, filteredQueued, filteredRecent]);

  const poolWorktrees = useMemo(() => {
    if (!state) return [];
    return state.worktrees.filter(
      (w) =>
        !w.is_main ||
        Boolean(state.config.use_main_worktree) ||
        Boolean(w.locked)
    );
  }, [state]);

  const availableCepsCount = useMemo(
    () =>
      poolWorktrees.filter(
        (w) => !w.locked && (!w.is_main || (!w.dirty && !w.marker))
      ).length,
    [poolWorktrees]
  );

  const handleTick = async () => {
    setBusyAction("tick");
    try {
      const res = await triggerTick();
      setState(res.state);
      notify(res.message, "success");
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setBusyAction(null);
    }
  };

  const isCleaning =
    busyAction === "clean" || Boolean(busyAction?.startsWith("clean-group:"));

  const handleCleanCompleted = async (all = false) => {
    setBusyAction("clean");
    try {
      const res = await cleanRuns({ all });
      setState(res.state);
      if (
        selection?.kind === "run" &&
        !res.state.recent.some((r) => r.run_id === selection.id) &&
        !res.state.active.some((r) => r.run_id === selection.id)
      ) {
        setSelection(null);
        setMobilePane("list");
      }
      notify(res.message, "success");
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setBusyAction(null);
    }
  };

  const handleCleanGroup = async (
    groupKey: string,
    groupValue: string | null,
    filterSpec: string,
    groupLabel: string,
    cleanableRunIds: string[]
  ) => {
    if (cleanableRunIds.length === 0) return;
    const totalGroupCleanableCount = (state?.recent ?? []).filter((r) => {
      if (r.status !== "completed" && r.status !== "no_changes") {
        return false;
      }
      const vals = normalizeLabelValues(r.labels?.[groupKey]);
      return groupValue === null
        ? vals.length === 0
        : vals.includes(groupValue);
    }).length;
    const includeIds = cleanableRunIds.length !== totalGroupCleanableCount;
    setBusyAction(`clean-group:${filterSpec}`);
    try {
      const res = await cleanRuns(
        includeIds
          ? { filter: [filterSpec], ids: cleanableRunIds }
          : { filter: [filterSpec] }
      );
      setState(res.state);
      if (
        selection?.kind === "run" &&
        !res.state.recent.some((r) => r.run_id === selection.id) &&
        !res.state.active.some((r) => r.run_id === selection.id)
      ) {
        setSelection(null);
      }
      notify(`Cleaned completed runs in ${groupLabel}`, "success");
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setBusyAction(null);
    }
  };

  const handleCreateCep = async () => {
    setBusyAction("create-cep");
    try {
      const res = await createWorktree();
      setState(res.state);
      notify(res.message, "success");
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setBusyAction(null);
    }
  };

  const handleToggleMainPool = async () => {
    if (!state) return;
    const nextEnabled = !state.config.use_main_worktree;
    setBusyAction("toggle-main-pool");
    try {
      const res = await setMainWorktreePool(nextEnabled);
      setState(res.state);
      notify(res.message, "success");
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setBusyAction(null);
    }
  };

  const handleReleaseCep = async (name: string, dirty = false) => {
    if (
      dirty &&
      !window.confirm(
        `Worktree '${name}' has uncommitted changes. Force release it anyway?`
      )
    ) {
      return;
    }
    setBusyAction(`release-${name}`);
    try {
      const res = await releaseWorktree(name, { force: dirty });
      setState(res.state);
      notify(res.message, "success");
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setBusyAction(null);
    }
  };

  const toggleGroupCollapse = (groupId: string) => {
    setCollapsedGroups((prev) => ({
      ...prev,
      [groupId]: !prev[groupId],
    }));
  };

  const copyToClipboard = useCallback(
    (text: string, label: string) => {
      void navigator.clipboard.writeText(text);
      notify(`Copied ${label} to clipboard`, "info");
    },
    [notify]
  );

  const renderActiveRunCard = (run: RunView) => {
    const isSelected =
      selection?.kind === "run" && selection.id === run.run_id;
    const prs = parsePrEntries(run.pr_urls);
    const turnCount = run.turn_count ?? run.turns?.length ?? 1;
    return (
      <div
        key={run.run_id}
        role="button"
        tabIndex={0}
        className={`list-card ${isSelected ? "selected" : ""}`}
        onClick={() => {
          setSelection({ kind: "run", id: run.run_id });
          setMobilePane("detail");
        }}
        onKeyDown={(e) => {
          if (
            e.target === e.currentTarget &&
            (e.key === "Enter" || e.key === " ")
          ) {
            e.preventDefault();
            setSelection({ kind: "run", id: run.run_id });
            setMobilePane("detail");
          }
        }}
      >
        <div className="card-row-top">
          <span className="status-badge badge-cyan">
            {run.marker ?? "🤖"} running
          </span>
          {run.pause_requested && (
            <span className="status-badge badge-yellow">⏸ pausing</span>
          )}
          <span className="cep-tag">
            🌿 {run.cep}
            {run.attached ? " 👀 attached" : " (detached)"}
          </span>
          {turnCount > 1 && (
            <span className="count-pill turn-count-pill turn-count-badge">
              {turnCount} turns
            </span>
          )}
          {renderPendingFollowupBadge(run.pending_task)}
          {prs.map((pr) => (
            <PrTagPill
              key={pr.url}
              prUrl={pr.url}
              number={pr.number}
              onCopy={copyToClipboard}
            />
          ))}
          <span className="duration-tag">{run.duration_label}</span>
        </div>
        <div className="card-title">
          {run.title || run.prompt_preview || run.branch}
        </div>
        <LabelChips
          labels={run.labels}
          activeFilter={searchQuery.trim()}
          onFilterLabel={handleFilterByLabel}
          insideButton
        />
        <div className="card-meta">
          <code>{run.branch}</code>
          <span>
            {run.profile}
            {run.model ? `:${run.model}` : ""}
          </span>
        </div>
      </div>
    );
  };

  const renderQueuedTaskCard = (task: QueuedTask, fallbackIdx: number) => {
    const isSelected =
      selection?.kind === "task" && selection.id === task.task_id;
    const queuePos = queueIndexById.get(task.task_id) ?? fallbackIdx + 1;
    return (
      <div
        key={task.task_id}
        role="button"
        tabIndex={0}
        className={`list-card ${isSelected ? "selected" : ""}`}
        onClick={() => {
          setSelection({ kind: "task", id: task.task_id });
          setMobilePane("detail");
        }}
        onKeyDown={(e) => {
          if (
            e.target === e.currentTarget &&
            (e.key === "Enter" || e.key === " ")
          ) {
            e.preventDefault();
            setSelection({ kind: "task", id: task.task_id });
            setMobilePane("detail");
          }
        }}
      >
        <div className="card-row-top">
          <span className="status-badge badge-yellow">#{queuePos} queued</span>
          {task.hold && (
            <span className="status-badge badge-orange">⏸ held</span>
          )}
          {task.last_error && (
            <span className="status-badge badge-red" title={task.last_error}>
              ⚠ Needs Fixing
            </span>
          )}
          {!task.hold && !task.last_error && task.blocked_reason && (
            <span
              className="status-badge badge-orange"
              title={task.blocked_reason}
            >
              ⏳ branch in use
            </span>
          )}
          <span className="profile-tag">
            {task.effective_profile ?? "(unset)"}
            {task.effective_model ? `:${task.effective_model}` : ""}
          </span>
        </div>
        <div className="card-title">{task.title || firstLine(task.prompt)}</div>
        <LabelChips
          labels={task.labels}
          activeFilter={searchQuery.trim()}
          onFilterLabel={handleFilterByLabel}
          insideButton
        />
        <div className="card-meta">
          <code>{task.branch ?? "(auto branch)"}</code>
          <span className="mono-id">{task.task_id}</span>
        </div>
      </div>
    );
  };

  const renderFinishedRunCard = (run: RunView) => {
    const isSelected =
      selection?.kind === "run" && selection.id === run.run_id;
    const meta = statusMeta(run.status);
    const prs = parsePrEntries(run.pr_urls);
    const turnCount = run.turn_count ?? run.turns?.length ?? 1;
    return (
      <div
        key={run.run_id}
        role="button"
        tabIndex={0}
        className={`list-card ${isSelected ? "selected" : ""} ${
          !run.seen ? "unread-card" : ""
        }`}
        onClick={() => {
          setSelection({ kind: "run", id: run.run_id });
          setMobilePane("detail");
        }}
        onKeyDown={(e) => {
          if (
            e.target === e.currentTarget &&
            (e.key === "Enter" || e.key === " ")
          ) {
            e.preventDefault();
            setSelection({ kind: "run", id: run.run_id });
            setMobilePane("detail");
          }
        }}
      >
        <div className="card-row-top">
          <span className={`status-badge badge-${meta.tone}`}>
            {!run.seen ? "✨ " : ""}
            {meta.badge} {meta.label}
          </span>
          <span className="cep-tag">
            🌿 {run.cep}
            {run.cep_held ? " 🔒" : ""}
          </span>
          {turnCount > 1 && (
            <span className="count-pill turn-count-pill turn-count-badge">
              {turnCount} turns
            </span>
          )}
          {renderPendingFollowupBadge(run.pending_task)}
          {prs.map((pr) => (
            <PrTagPill
              key={pr.url}
              prUrl={pr.url}
              number={pr.number}
              onCopy={copyToClipboard}
            />
          ))}
          <span className="duration-tag">{run.duration_label}</span>
        </div>
        <div className="card-title">
          {run.title ||
            run.prompt_preview ||
            (run.summary ? firstLine(run.summary) : "") ||
            run.branch}
        </div>
        <LabelChips
          labels={run.labels}
          activeFilter={searchQuery.trim()}
          onFilterLabel={handleFilterByLabel}
          insideButton
        />
        <div className="card-meta">
          <code>{run.branch}</code>
          <span>
            {run.end_sha && run.end_sha !== run.start_sha
              ? `${shortSha(run.start_sha)}..${shortSha(run.end_sha)}`
              : "no commits"}
          </span>
        </div>
      </div>
    );
  };

  const renderStatusFilterChips = () => (
    <div className="filter-chips">
      {[
        { id: "all", label: "All" },
        { id: "unread", label: "✨ Unread" },
        { id: "paused", label: "⏸ Paused" },
        { id: "completed", label: "✔ Completed" },
        { id: "no_changes", label: "💬 No Changes" },
        { id: "dirty", label: "⚠️ Dirty" },
        { id: "crashed", label: "⚠️ Crashed" },
        { id: "failed", label: "✖ Failed" },
        { id: "cancelled", label: "✖ Cancelled" },
      ].map((chip) => (
        <button
          key={chip.id}
          type="button"
          aria-pressed={statusFilter === chip.id}
          className={`chip ${statusFilter === chip.id ? "chip-active" : ""}`}
          onClick={() => setStatusFilter(chip.id)}
        >
          {chip.label}
        </button>
      ))}
    </div>
  );

  if (loading && !state && !parcellesLoaded) {
    return (
      <div className="app-loading">
        <div className="spinner" />
        <p>Loading Vignoble Saisonnier UI…</p>
      </div>
    );
  }

  return (
    <div className="app-shell">
      {/* Top Header Bar */}
      <header className="topbar">
        <div className="topbar-brand">
          <span className="brand-logo" aria-hidden="true">
            🍇
          </span>
          <div className="brand-content">
            <div className="brand-title-row">
              <h1 className="brand-title">vignoble ui</h1>
              <span className="version-badge">
                v{state?.version ?? serverVersion}
              </span>
              {parcelles.length > 0 ? (
                <div className="parcelle-selector-group">
                  <ParcellePicker
                    parcelles={parcelles}
                    selectedParcelleId={selectedParcelleId}
                    onSelectParcelle={handleSelectParcelle}
                  />
                  {activeParcelle?.is_current && !activeParcelle.planted && (
                    <span className="plant-parcelle-wrapper">
                      <button
                        type="button"
                        className="btn btn-xs btn-secondary plant-parcelle-btn"
                        disabled={busyAction === "plant-parcelle"}
                        onClick={() => void handlePlantCurrentParcelle()}
                        title={PLANT_PARCELLE_TOOLTIP}
                        aria-describedby="plant-parcelle-tooltip"
                      >
                        {busyAction === "plant-parcelle"
                          ? "Planting…"
                          : "🌱 Plant"}
                      </button>
                      <span
                        id="plant-parcelle-tooltip"
                        className="plant-parcelle-tooltip"
                        role="tooltip"
                      >
                        {PLANT_PARCELLE_TOOLTIP}
                      </span>
                    </span>
                  )}
                </div>
              ) : (
                <span className="repo-badge">
                  {state?.repo_name ?? "no-parcelle"}
                </span>
              )}
            </div>
            <p className="brand-subtitle">
              {activeParcelle?.is_remote && activeParcelle.host
                ? `${activeParcelle.host}:${
                    state?.main_repo_root ?? activeParcelle.path
                  }`
                : state?.main_repo_root ??
                  activeParcelle?.path ??
                  "Launched outside a Git repository"}
            </p>
          </div>
        </div>

        <div className="topbar-right">
          <div className="topbar-actions">
            <button
              type="button"
              className="btn btn-secondary"
              disabled={!state}
              aria-expanded={showWorktreeDrawer}
              onClick={() => setShowWorktreeDrawer((v) => !v)}
            >
              🌿 Worktree Pool{state ? ` (${poolWorktrees.length})` : ""}
            </button>
            <button
              type="button"
              className="btn btn-secondary"
              disabled={!state || busyAction === "tick"}
              onClick={handleTick}
              title="Claim available ceps for queued tasks and reconcile crashed sessions"
            >
              ⚡ Tick Queue
            </button>
            <button
              type="button"
              className="btn btn-secondary"
              disabled={!state || isCleaning}
              onClick={() => void handleCleanCompleted(false)}
              title="Remove completed & no_changes run receipts and release held ceps"
            >
              🧹 Clean Completed
            </button>
            <button
              type="button"
              className="btn btn-primary"
              disabled={!state}
              onClick={() => openEnqueueWithLabels({})}
            >
              + Enqueue Task
            </button>
          </div>

          <div className="topbar-stats">
            <div className="stat-pill">
              <span className="stat-dot dot-cyan" />
              <span className="stat-label">Active</span>
              <strong className="stat-value">
                {state ? state.active.length : "…"}
              </strong>
            </div>
            <div className="stat-pill">
              <span className="stat-dot dot-yellow" />
              <span className="stat-label">Queued</span>
              <strong className="stat-value">
                {state ? state.queued.length : "…"}
              </strong>
            </div>
            <div className="stat-pill">
              <span className="stat-dot dot-green" />
              <span className="stat-label">Free Ceps</span>
              <strong className="stat-value">
                {state
                  ? `${availableCepsCount} / ${poolWorktrees.length}`
                  : "…"}
              </strong>
            </div>
          </div>
        </div>
      </header>

      {/* Optional Worktree Pool Drawer */}
      {showWorktreeDrawer && state && (
        <section className="worktree-drawer">
          <div className="drawer-header">
            <div>
              <h2>Cep Worktree Pool</h2>
              <p className="muted-text">
                Long-living reusable worktrees available for saisonnier workers
              </p>
            </div>
            <div className="drawer-actions">
              <label className="drawer-toggle">
                <input
                  type="checkbox"
                  checked={Boolean(state.config.use_main_worktree)}
                  disabled={busyAction === "toggle-main-pool"}
                  onChange={() => void handleToggleMainPool()}
                />
                <span>
                  Allow claiming <code>main</code> worktree when pool is full
                </span>
              </label>
              <button
                type="button"
                className="btn btn-primary btn-sm"
                disabled={busyAction === "create-cep"}
                onClick={handleCreateCep}
              >
                + Create Cep Worktree
              </button>
              <button
                type="button"
                className="btn btn-ghost btn-sm"
                onClick={() => setShowWorktreeDrawer(false)}
              >
                Close
              </button>
            </div>
          </div>

          {poolWorktrees.length === 0 ? (
            <div className="empty-inline">
              No pooled cep worktrees yet. Click{" "}
              <strong>+ Create Cep Worktree</strong> to add a grape worktree to
              the pool.
            </div>
          ) : (
            <div className="worktree-grid">
              {poolWorktrees.map((wt: WorktreeView) => {
                const parsedLock = wt.locked
                  ? parseWorktreeLockRunId(wt.locked)
                  : null;
                return (
                  <div
                    key={wt.short_name}
                    className={`worktree-card ${
                      wt.locked ? "wt-locked" : "wt-free"
                    }`}
                  >
                    <div className="wt-card-top">
                      <span
                        className="wt-name"
                        title={
                          wt.marker && wt.marker_pid
                            ? `Agent ${wt.marker} (pid ${wt.marker_pid})`
                            : undefined
                        }
                      >
                        {wt.marker ? `${wt.marker} ` : ""}
                        {wt.short_name}
                        {wt.marker && !wt.locked && wt.marker_pid ? (
                          <span className="muted-text">{` (pid ${wt.marker_pid})`}</span>
                        ) : null}
                      </span>
                      <div className="wt-badges">
                        {wt.is_main && (
                          <span className="badge badge-grey">
                            {state.config.use_main_worktree
                              ? "(main, pooled)"
                              : "(main)"}
                          </span>
                        )}
                        {wt.attached && (
                          <span className="badge badge-cyan">👀 attached</span>
                        )}
                        <span
                          className={`badge ${
                            wt.locked ? "badge-orange" : "badge-green"
                          }`}
                        >
                          {wt.locked ? "🔒 claimed" : "available"}
                        </span>
                      </div>
                    </div>
                    <div className="wt-branch">
                      {wt.branch ? (
                        <>
                          <code>{wt.branch}</code>
                          {wt.dirty && (
                            <span className="badge badge-red">dirty</span>
                          )}
                        </>
                      ) : (
                        <span className="muted-text">
                          (detached @ {shortSha(wt.head_sha)})
                        </span>
                      )}
                    </div>
                    {wt.locked && (
                      <div className="wt-lock-reason" title={wt.locked}>
                        {parsedLock ? (
                          <>
                            <span>{parsedLock.prefix}</span>
                            <button
                              type="button"
                              className="btn-link wt-run-link"
                              title={`Inspect run ${parsedLock.runId}`}
                              onClick={() => {
                                setSelection({
                                  kind: "run",
                                  id: parsedLock.runId,
                                });
                                setMobilePane("detail");
                              }}
                            >
                              {parsedLock.runId}
                            </button>
                            {parsedLock.suffix && (
                              <span>{parsedLock.suffix}</span>
                            )}
                          </>
                        ) : (
                          wt.locked
                        )}
                      </div>
                    )}
                    <div className="wt-card-footer">
                      <span className="wt-path" title={wt.path}>
                        {wt.path}
                      </span>
                      {(Boolean(wt.locked) ||
                        (!wt.is_main && !wt.is_detached)) && (
                        <button
                          type="button"
                          className="btn btn-ghost btn-xs"
                          disabled={busyAction === `release-${wt.short_name}`}
                          onClick={() =>
                            void handleReleaseCep(wt.short_name, wt.dirty)
                          }
                        >
                          Release
                        </button>
                      )}
                    </div>
                  </div>
                );
              })}
            </div>
          )}
        </section>
      )}

      {error && (
        <div
          className={`error-banner ${
            error.includes("SSH auth required") ? "ssh-auth-banner" : ""
          }`}
        >
          <span>
            {error.includes("SSH auth required")
              ? error
              : `Connection error: ${error}`}
          </span>
          <div className="banner-actions">
            {error.includes("SSH auth required") && activeParcelle && (
              <button
                type="button"
                className="btn btn-sm btn-secondary"
                onClick={() => {
                  void navigator.clipboard.writeText(
                    `vignoble visit ${activeParcelle.id}`
                  );
                  notify("Copied vignoble visit command to clipboard", "info");
                }}
              >
                Copy `vignoble visit {activeParcelle.id}`
              </button>
            )}
            <button
              type="button"
              className="btn btn-sm btn-secondary"
              onClick={() => {
                if (selectedParcelleIdRef.current) {
                  void loadState({ force: true });
                } else {
                  void loadParcelles();
                }
              }}
            >
              Retry
            </button>
          </div>
        </div>
      )}

      {parcellesLoaded && parcelles.length === 0 && !state ? (
        <main className="inspector empty-parcelles-state">
          <div className="empty-inspector">
            <div className="empty-icon">🌱</div>
            <h2>No parcelles planted yet</h2>
            <p className="muted-text">
              <code>vignoble ui</code> was started outside a Git repository and
              no parcelles are registered in{" "}
              <code>~/.config/vignoble/parcelles.toml</code>. Plant a local or
              remote repository from your terminal to manage it here:
            </p>
            <div className="cli-copy-row">
              <code>vignoble plant ~/path/to/repo</code>
              <button
                type="button"
                className="btn btn-xs btn-secondary"
                onClick={() => {
                  void navigator.clipboard.writeText(
                    "vignoble plant ~/path/to/repo"
                  );
                  notify("Copied vignoble plant command to clipboard", "info");
                }}
              >
                Copy
              </button>
            </div>
            <div className="empty-actions">
              <button
                type="button"
                className="btn btn-primary"
                onClick={() => void loadParcelles()}
              >
                ↻ Refresh Parcelles
              </button>
            </div>
          </div>
        </main>
      ) : (
      /* Main Split Workspace */
      <div className={`workspace mobile-pane-${mobilePane}`}>
        {/* Left Sidebar: Queue, Active Workers & Run History */}
        <aside className="sidebar">
          <HostPanel
            parcelles={parcelles}
            observations={hostObservations}
            activeHostKey={
              activeParcelle?.host_key.trim() ||
              activeParcelle?.host?.trim() ||
              (activeParcelle ? "local" : null)
            }
            hostUpdates={hostUpdates}
            onUpdateHost={(host) => void handleUpdateHost(host)}
          />
          <div className="sidebar-Search">
            <input
              type="search"
              className="input search-input"
              aria-label="Filter tasks, runs, branches, ceps, and labels"
              placeholder="Filter tasks, runs, branches, labels (key:value)…"
              disabled={!state}
              value={searchQuery}
              onChange={(e) => setSearchQuery(e.target.value)}
            />
            <div className="sidebar-controls-row">
              <label className="group-by-control">
                <span className="group-by-label">Group by</span>
                <select
                  className="input group-by-select"
                  aria-label="Group sidebar items by label key"
                  disabled={!state}
                  value={effectiveGroupBy}
                  onChange={(e) => setUserGroupBy(e.target.value)}
                >
                  <option value="none">None (by status)</option>
                  {groupByOptions.map((k) => (
                    <option key={k} value={k}>
                      label: {k}
                    </option>
                  ))}
                </select>
              </label>
              {searchQuery.trim() && (
                <button
                  type="button"
                  className="btn-link"
                  onClick={() => setSearchQuery("")}
                  title="Clear search filter"
                >
                  Clear filter
                </button>
              )}
            </div>
          </div>

          <div className="sidebar-scroll">
            {!state ? (
              <div
                className="sidebar-loading"
                role="status"
                aria-live="polite"
              >
                <div className="spinner" />
                <p className="sidebar-loading-title">
                  {activeParcelle
                    ? `Loading ${activeParcelle.name}…`
                    : "Loading parcelle state…"}
                </p>
                <p className="muted-text">
                  Fetching active workers, queued tasks, and recent runs…
                </p>
              </div>
            ) : effectiveGroupBy === "none" ? (
              <>
                {/* Section 1: Active Workers */}
                <div className="list-section">
                  <div className="section-header">
                    <h3>Active Workers</h3>
                    <span className="count-pill">{filteredActive.length}</span>
                  </div>
                  {filteredActive.length === 0 ? (
                    <div className="empty-section">
                      No active workers running
                    </div>
                  ) : (
                    <div className="item-list">
                      {filteredActive.map((run) => renderActiveRunCard(run))}
                    </div>
                  )}
                </div>

                {/* Section 2: Queued Tasks */}
                <div className="list-section">
                  <div className="section-header">
                    <h3>Queued Tasks</h3>
                    <div className="section-header-right">
                      <span className="count-pill">
                        {filteredQueued.length}
                      </span>
                      <button
                        type="button"
                        className="btn-link"
                        onClick={() => openEnqueueWithLabels({})}
                      >
                        + Add
                      </button>
                    </div>
                  </div>
                  {filteredQueued.length === 0 ? (
                    <div className="empty-section">
                      Queue is empty. Enqueue a task to run on an available cep.
                    </div>
                  ) : (
                    <div className="item-list">
                      {filteredQueued.map((task, idx) =>
                        renderQueuedTaskCard(task, idx)
                      )}
                    </div>
                  )}
                </div>

                {/* Section 3: Recent Runs */}
                <div className="list-section">
                  <div className="section-header">
                    <h3>Finished Runs</h3>
                    <span className="count-pill">{filteredRecent.length}</span>
                  </div>

                  {renderStatusFilterChips()}

                  {filteredRecent.length === 0 ? (
                    <div className="empty-section">
                      No matching finished runs
                    </div>
                  ) : (
                    <div className="item-list">
                      {filteredRecent.map((run) => renderFinishedRunCard(run))}
                    </div>
                  )}
                </div>
              </>
            ) : (
              <>
                <div className="list-section">
                  <div className="section-header">
                    <h3>Grouped by {effectiveGroupBy}</h3>
                    <div className="section-header-right">
                      <span className="count-pill">{labelGroups.length}</span>
                      <button
                        type="button"
                        className="btn-link"
                        onClick={() => openEnqueueWithLabels({})}
                      >
                        + Add Task
                      </button>
                    </div>
                  </div>
                  {renderStatusFilterChips()}
                </div>

                {labelGroups.length === 0 ? (
                  <div className="empty-section">
                    No tasks or runs match the current filter.
                  </div>
                ) : (
                  <div className="label-groups-list">
                    {labelGroups.map((group) => {
                      const groupId =
                        group.value !== null
                          ? `${effectiveGroupBy}:${group.value}`
                          : `${effectiveGroupBy}:__unlabeled__`;
                      const isCollapsed = !!collapsedGroups[groupId];
                      const totalCount =
                        group.active.length +
                        group.queued.length +
                        group.recent.length;
                      const cleanableRunIds = group.recent
                        .filter(
                          (r) =>
                            r.status === "completed" ||
                            r.status === "no_changes"
                        )
                        .map((r) => r.run_id);
                      const filterSpec =
                        group.value !== null
                          ? `${effectiveGroupBy}:${group.value}`
                          : `-${effectiveGroupBy}`;
                      const groupLabel =
                        group.value !== null
                          ? `${effectiveGroupBy}:${group.value}`
                          : "(unlabeled)";

                      return (
                        <div key={groupId} className="label-group">
                          <div className="label-group-header">
                            <button
                              type="button"
                              className="label-group-toggle"
                              aria-expanded={!isCollapsed}
                              onClick={() => toggleGroupCollapse(groupId)}
                            >
                              <span className="group-chevron">
                                {isCollapsed ? "▸" : "▾"}
                              </span>
                              {group.value !== null ? (
                                <span className="group-title">
                                  <span className="group-key">
                                    {effectiveGroupBy}:
                                  </span>{" "}
                                  <strong className="group-val">
                                    {group.value}
                                  </strong>
                                </span>
                              ) : (
                                <span className="group-title group-unlabeled">
                                  (unlabeled)
                                </span>
                              )}
                            </button>

                            <div className="label-group-meta">
                              {group.active.length > 0 && (
                                <span
                                  className="badge badge-cyan"
                                  title="Active workers"
                                >
                                  🤖 {group.active.length}
                                </span>
                              )}
                              {group.queued.length > 0 && (
                                <span
                                  className="badge badge-yellow"
                                  title="Queued tasks"
                                >
                                  • {group.queued.length}
                                </span>
                              )}
                              {group.recent.length > 0 && (
                                <span
                                  className="count-pill"
                                  title="Finished runs"
                                >
                                  {group.recent.length} done
                                </span>
                              )}
                              {group.active.length === 0 &&
                                group.queued.length === 0 &&
                                group.recent.length === 0 && (
                                  <span className="count-pill">
                                    {totalCount}
                                  </span>
                                )}
                              {(group.value !== null ||
                                cleanableRunIds.length > 0) && (
                                <button
                                  type="button"
                                  className="btn-link group-clean-btn"
                                  disabled={
                                    cleanableRunIds.length === 0 || isCleaning
                                  }
                                  title={
                                    cleanableRunIds.length > 0
                                      ? `Clean ${
                                          cleanableRunIds.length
                                        } completed/no_changes run${
                                          cleanableRunIds.length === 1
                                            ? ""
                                            : "s"
                                        } in ${groupLabel}`
                                      : `No completed or no_changes runs to clean in ${groupLabel}`
                                  }
                                  aria-label={`Clean completed runs in ${groupLabel}`}
                                  onClick={() =>
                                    void handleCleanGroup(
                                      effectiveGroupBy,
                                      group.value,
                                      filterSpec,
                                      groupLabel,
                                      cleanableRunIds
                                    )
                                  }
                                >
                                  🧹
                                </button>
                              )}
                              {group.value !== null && (
                                <button
                                  type="button"
                                  className="btn-link group-add-btn"
                                  title={`Enqueue task with ${effectiveGroupBy}:${group.value}`}
                                  onClick={() =>
                                    openEnqueueWithLabels({
                                      [effectiveGroupBy]: [group.value!],
                                    })
                                  }
                                >
                                  +
                                </button>
                              )}
                            </div>
                          </div>

                          {!isCollapsed && (
                            <div className="item-list label-group-items">
                              {group.active.map((run) =>
                                renderActiveRunCard(run)
                              )}
                              {group.queued.map((task, idx) =>
                                renderQueuedTaskCard(task, idx)
                              )}
                              {group.recent.map((run) =>
                                renderFinishedRunCard(run)
                              )}
                            </div>
                          )}
                        </div>
                      );
                    })}
                  </div>
                )}
              </>
            )}
          </div>
        </aside>

        {/* Right Detail Inspector: Edit Queued Task OR Review/Manage/Resume Run */}
        <main className="inspector">
          {selection?.kind === "task" && selectedTask && state ? (
            <QueuedTaskInspector
              key={selectedTask.task_id}
              task={selectedTask}
              state={state}
              existingLabels={existingLabels}
              activeFilter={searchQuery.trim()}
              onFilterLabel={handleFilterByLabel}
              onStateUpdate={(next) => setState(next)}
              onRunStarted={(next, taskId) => {
                setState(next);
                const started =
                  next.active.find((r) => r.task_id === taskId) ??
                  next.recent.find((r) => r.task_id === taskId) ??
                  next.active.find((r) => r.pending_task?.task_id === taskId) ??
                  next.recent.find((r) => r.pending_task?.task_id === taskId);
                if (started) {
                  setSelection({ kind: "run", id: started.run_id });
                  setMobilePane("detail");
                } else if (!next.queued.some((t) => t.task_id === taskId)) {
                  setSelection(null);
                  setMobilePane("list");
                }
              }}
              onDeleted={() => {
                setSelection(null);
                setMobilePane("list");
              }}
              onBackToList={() => setMobilePane("list")}
              notify={notify}
            />
          ) : selection?.kind === "run" ? (
            <RunInspector
              key={selection.id}
              runId={selection.id}
              detail={
                runDetail?.receipt.run_id === selection.id ? runDetail : null
              }
              loading={detailLoading}
              state={state}
              existingLabels={existingLabels}
              activeParcelle={activeParcelle}
              activeFilter={searchQuery.trim()}
              onFilterLabel={handleFilterByLabel}
              onStateUpdate={(next) => setState(next)}
              onReceiptUpdated={(nextReceipt) =>
                setRunDetail((prev) =>
                  prev && prev.receipt.run_id === nextReceipt.run_id
                    ? { ...prev, receipt: nextReceipt }
                    : prev
                )
              }
              onRefreshDetail={() => void refreshRunDetail(selection.id, false)}
              onSelectTask={(taskId) =>
                setSelection({ kind: "task", id: taskId })
              }
              onRemoved={() => {
                setSelection(null);
                setMobilePane("list");
              }}
              onBackToList={() => setMobilePane("list")}
              notify={notify}
            />
          ) : (
            <div className="empty-inspector">
              <div className="mobile-back-bar">
                <button
                  type="button"
                  className="btn btn-secondary btn-sm mobile-back-btn"
                  onClick={() => setMobilePane("list")}
                >
                  ← Queue &amp; Runs
                </button>
              </div>
              <div className="empty-icon">🍇</div>
              <h2>Select a queued task or run to inspect</h2>
              <p className="muted-text">
                Choose a queued task on the left to edit its prompt, branch,
                base ref, profile, model, or labels, or select an
                active/finished run to review commits, diffs, logs, labels, and
                resume sessions.
              </p>
              <div className="empty-actions">
                <button
                  type="button"
                  className="btn btn-primary"
                  disabled={!state}
                  onClick={() => openEnqueueWithLabels({})}
                >
                  + Enqueue New Task
                </button>
                {state && poolWorktrees.length === 0 && (
                  <button
                    type="button"
                    className="btn btn-secondary"
                    onClick={handleCreateCep}
                  >
                    + Create Pool Worktree
                  </button>
                )}
              </div>
            </div>
          )}
        </main>
      </div>
      )}

      {/* Enqueue Modal */}
      {showEnqueueModal && state && (
        <EnqueueModal
          state={state}
          existingLabels={existingLabels}
          initialLabels={enqueueInitialLabels}
          onClose={() => setShowEnqueueModal(false)}
          onCreated={(nextState, prevIds) => {
            setShowEnqueueModal(false);
            if (!nextState) {
              void loadState({ force: true });
              return;
            }
            loadStateSeqRef.current += 1;
            loadStateInFlightParcelleRef.current = null;
            setState(nextState);
            const newRun =
              nextState.active.find((r) => !prevIds.active.has(r.run_id)) ??
              nextState.recent.find((r) => !prevIds.recent.has(r.run_id));
            const newTask = nextState.queued.find(
              (t) => !prevIds.queued.has(t.task_id)
            );
            if (newRun) {
              setSelection({ kind: "run", id: newRun.run_id });
              setMobilePane("detail");
            } else if (newTask) {
              setSelection({ kind: "task", id: newTask.task_id });
              setMobilePane("detail");
            } else if (nextState.queued.length > 0) {
              const newest = nextState.queued[nextState.queued.length - 1];
              setSelection({ kind: "task", id: newest.task_id });
              setMobilePane("detail");
            }
          }}
          notify={notify}
        />
      )}

      {/* Toast Notification */}
      {toast && (
        <div className={`toast toast-${toast.tone}`} role="status">
          <span>{toast.message}</span>
          <button
            type="button"
            className="toast-close"
            aria-label="Dismiss notification"
            onClick={() => setToast(null)}
          >
            ×
          </button>
        </div>
      )}
    </div>
  );
}

/* ============================================================================
 * Label Chips & Label Editor Components
 * ========================================================================== */

function LabelChips({
  labels,
  activeFilter,
  onFilterLabel,
  insideButton = false,
}: {
  labels: Record<string, string[]> | undefined | null;
  activeFilter?: string;
  onFilterLabel?: (spec: string) => void;
  insideButton?: boolean;
}): React.ReactElement | null {
  const entries = useMemo(() => sortedLabelEntries(labels), [labels]);
  if (entries.length === 0) return null;

  return (
    <div className="label-chips-row">
      {entries.map(([k, v]) => {
        const spec = `${k}:${v}`;
        const isActive =
          activeFilter === spec || activeFilter === `${k}=${v}`;
        const cls = `label-chip ${
          k === "feature" ? "label-chip-feature" : ""
        } ${isActive ? "label-chip-active" : ""}`;

        if (insideButton) {
          return (
            <span
              key={spec}
              role={onFilterLabel ? "button" : undefined}
              tabIndex={onFilterLabel ? 0 : undefined}
              className={cls}
              title={`Filter by ${spec}`}
              onClick={(e) => {
                if (onFilterLabel) {
                  e.stopPropagation();
                  onFilterLabel(spec);
                }
              }}
              onKeyDown={(e) => {
                if (
                  onFilterLabel &&
                  (e.key === "Enter" || e.key === " ")
                ) {
                  e.preventDefault();
                  e.stopPropagation();
                  onFilterLabel(spec);
                }
              }}
            >
              <span className="label-chip-key">{k}</span>
              <span className="label-chip-sep">:</span>
              <span className="label-chip-val">{v}</span>
            </span>
          );
        }

        return (
          <button
            key={spec}
            type="button"
            className={cls}
            title={`Filter by ${spec}`}
            onClick={() => onFilterLabel?.(spec)}
          >
            <span className="label-chip-key">{k}</span>
            <span className="label-chip-sep">:</span>
            <span className="label-chip-val">{v}</span>
          </button>
        );
      })}
    </div>
  );
}

interface LabelAutocompleteInputProps {
  value: string;
  onChange: (next: string) => void;
  existingLabels: Record<string, string[]>;
  onCommit?: (val: string) => void;
  onBlurCommit?: (val: string) => void;
  onEscapeClose?: () => void;
  disabled?: boolean;
  autoFocus?: boolean;
  className?: string;
  placeholder?: string;
  ariaLabel?: string;
}

function LabelAutocompleteInput({
  value,
  onChange,
  existingLabels,
  onCommit,
  onBlurCommit,
  onEscapeClose,
  disabled = false,
  autoFocus = false,
  className,
  placeholder,
  ariaLabel,
}: LabelAutocompleteInputProps): React.ReactElement {
  const listboxId = useId();
  const inputRef = useRef<HTMLInputElement | null>(null);
  const menuRef = useRef<HTMLDivElement | null>(null);
  const [open, setOpen] = useState<boolean>(false);
  const [activeIndex, setActiveIndex] = useState<number>(-1);

  const suggestions = useMemo(
    () => getLabelAutocompleteSuggestions(value, existingLabels),
    [value, existingLabels]
  );

  const isOpen = open && !disabled && suggestions.length > 0;

  useEffect(() => {
    if (!isOpen || activeIndex < 0 || !menuRef.current) return;
    const activeEl = menuRef.current.children[activeIndex] as
      | HTMLElement
      | undefined;
    activeEl?.scrollIntoView?.({ block: "nearest" });
  }, [isOpen, activeIndex]);

  const applySuggestion = (s: LabelAutocompleteSuggestion) => {
    onChange(s.nextInput);
    if (s.stage === "key") {
      setOpen(true);
      setActiveIndex(-1);
    } else {
      setOpen(false);
      setActiveIndex(-1);
    }
    inputRef.current?.focus();
  };

  const handleKeyDown = (e: React.KeyboardEvent<HTMLInputElement>) => {
    if (e.key === "ArrowDown") {
      if (suggestions.length > 0) {
        e.preventDefault();
        setOpen(true);
        setActiveIndex((prev) => (prev + 1) % suggestions.length);
      }
      return;
    }

    if (e.key === "ArrowUp") {
      if (suggestions.length > 0) {
        e.preventDefault();
        setOpen(true);
        setActiveIndex((prev) =>
          prev <= 0 ? suggestions.length - 1 : prev - 1
        );
      }
      return;
    }

    if (e.key === "Tab") {
      if (isOpen && suggestions.length > 0) {
        e.preventDefault();
        const target = suggestions[activeIndex >= 0 ? activeIndex : 0];
        if (target) {
          applySuggestion(target);
        }
      }
      return;
    }

    if (e.key === "Enter") {
      const { isIncomplete } = parseActiveLabelSegment(value);

      if (
        isOpen &&
        suggestions.length > 0 &&
        (activeIndex >= 0 || isIncomplete)
      ) {
        e.preventDefault();
        const target = suggestions[activeIndex >= 0 ? activeIndex : 0];
        if (target) {
          applySuggestion(target);
        }
        return;
      }

      setOpen(false);
      setActiveIndex(-1);
      if (onCommit) {
        e.preventDefault();
        onCommit(value);
      }
      return;
    }

    if (e.key === "Escape") {
      if (isOpen) {
        e.preventDefault();
        e.stopPropagation();
        setOpen(false);
        setActiveIndex(-1);
        return;
      }
      if (onEscapeClose) {
        e.preventDefault();
        e.stopPropagation();
        onEscapeClose();
      }
    }
  };

  return (
    <div className="label-autocomplete">
      <input
        ref={inputRef}
        type="text"
        className={className ?? "input"}
        disabled={disabled}
        autoFocus={autoFocus}
        autoComplete="off"
        role="combobox"
        aria-autocomplete="list"
        aria-expanded={isOpen}
        aria-controls={isOpen ? listboxId : undefined}
        aria-activedescendant={
          isOpen && activeIndex >= 0
            ? `${listboxId}-opt-${activeIndex}`
            : undefined
        }
        aria-label={ariaLabel}
        placeholder={placeholder}
        value={value}
        onFocus={() => {
          setOpen(true);
          setActiveIndex(-1);
        }}
        onChange={(e) => {
          onChange(e.target.value);
          setOpen(true);
          setActiveIndex(-1);
        }}
        onBlur={() => {
          setOpen(false);
          setActiveIndex(-1);
          onBlurCommit?.(value);
        }}
        onKeyDown={handleKeyDown}
      />
      {isOpen && (
        <div
          ref={menuRef}
          id={listboxId}
          className="label-autocomplete-menu"
          role="listbox"
        >
          {suggestions.map((s, idx) => (
            <button
              key={s.id}
              id={`${listboxId}-opt-${idx}`}
              type="button"
              role="option"
              aria-selected={idx === activeIndex}
              className={`label-autocomplete-item ${
                idx === activeIndex ? "label-autocomplete-item-active" : ""
              }`}
              onMouseDown={(e) => {
                e.preventDefault();
              }}
              onMouseEnter={() => setActiveIndex(idx)}
              onClick={() => applySuggestion(s)}
            >
              <span className="label-autocomplete-main">
                <span className="label-autocomplete-key">{s.displayKey}</span>
                {s.value !== undefined && (
                  <span className="label-autocomplete-val">{s.value}</span>
                )}
              </span>
              {s.hint && (
                <span className="label-autocomplete-hint" title={s.hint}>
                  {s.hint}
                </span>
              )}
            </button>
          ))}
        </div>
      )}
    </div>
  );
}

interface LabelEditorProps {
  labels: Record<string, string[]>;
  onChange: (next: Record<string, string[]>) => void;
  pendingInput: string;
  onPendingInputChange: (val: string) => void;
  existingLabels: Record<string, string[]>;
  disabled?: boolean;
  notify: (msg: string, tone?: "success" | "error" | "info") => void;
}

function LabelEditor({
  labels,
  onChange,
  pendingInput,
  onPendingInputChange,
  existingLabels,
  disabled = false,
  notify,
}: LabelEditorProps): React.ReactElement {
  const entries = useMemo(() => sortedLabelEntries(labels), [labels]);
  const mergedExistingLabels = useMemo(
    () => mergeExistingLabels(existingLabels, labels),
    [existingLabels, labels]
  );

  const commitInput = (raw: string) => {
    const trimmed = raw.trim();
    if (!trimmed) return;
    const { next, error } = applyLabelSpecsClient(labels, trimmed);
    if (error) {
      notify(error, "error");
      return;
    }
    onChange(next);
    onPendingInputChange("");
  };

  const handleRemove = (key: string, value: string) => {
    const { next } = applyLabelSpecsClient(labels, `-${key}:${value}`);
    onChange(next);
  };

  return (
    <div className="label-editor">
      {entries.length > 0 && (
        <div className="label-chips-row">
          {entries.map(([k, v]) => (
            <span
              key={`${k}:${v}`}
              className={`label-chip label-chip-editable ${
                k === "feature" ? "label-chip-feature" : ""
              }`}
            >
              <span className="label-chip-key">{k}</span>
              <span className="label-chip-sep">:</span>
              <span className="label-chip-val">{v}</span>
              <button
                type="button"
                className="label-chip-remove"
                disabled={disabled}
                aria-label={`Remove label ${k}:${v}`}
                onClick={() => handleRemove(k, v)}
              >
                ×
              </button>
            </span>
          ))}
        </div>
      )}
      <div className="label-editor-input-row">
        <LabelAutocompleteInput
          className="input"
          disabled={disabled}
          ariaLabel="Add label"
          placeholder="Add label (e.g. feature:auth, env=staging) and press Enter…"
          value={pendingInput}
          onChange={onPendingInputChange}
          existingLabels={mergedExistingLabels}
          onCommit={(val) => commitInput(val)}
          onBlurCommit={(val) => {
            const trimmed = val.trim();
            if (!trimmed) return;
            const { next, error } = applyLabelSpecsClient(labels, trimmed);
            if (!error) {
              onChange(next);
              onPendingInputChange("");
            }
          }}
        />
        <button
          type="button"
          className="btn btn-secondary btn-sm"
          disabled={disabled || !pendingInput.trim()}
          onClick={() => commitInput(pendingInput)}
        >
          + Add Label
        </button>
      </div>
    </div>
  );
}

/* ============================================================================
 * Queued Task Inspector & Editor
 * ========================================================================== */

interface QueuedTaskInspectorProps {
  task: QueuedTask;
  state: AppStateResponse;
  existingLabels: Record<string, string[]>;
  activeFilter: string;
  onFilterLabel: (spec: string) => void;
  onStateUpdate: (state: AppStateResponse) => void;
  onRunStarted: (state: AppStateResponse, taskId: string) => void;
  onDeleted: () => void;
  onBackToList: () => void;
  notify: (msg: string, tone?: "success" | "error" | "info") => void;
}

function QueuedTaskInspector({
  task,
  state,
  existingLabels,
  activeFilter,
  onFilterLabel,
  onStateUpdate,
  onRunStarted,
  onDeleted,
  onBackToList,
  notify,
}: QueuedTaskInspectorProps): React.ReactElement {
  const [title, setTitle] = useState<string>(task.title ?? "");
  const [prompt, setPrompt] = useState<string>(task.prompt);
  const [branch, setBranch] = useState<string>(task.branch ?? "");
  const [base, setBase] = useState<string>(task.base ?? "");
  const [profile, setProfile] = useState<string>(task.profile ?? "");
  const [model, setModel] = useState<string>(task.model ?? "");
  const [showAddLabel, setShowAddLabel] = useState<boolean>(false);
  const [newLabelInput, setNewLabelInput] = useState<string>("");
  const [saving, setSaving] = useState<boolean>(false);

  const isDirty =
    title !== (task.title ?? "") ||
    prompt !== task.prompt ||
    branch !== (task.branch ?? "") ||
    base !== (task.base ?? "") ||
    profile !== (task.profile ?? "") ||
    model !== (task.model ?? "");

  const headerLabelEntries = useMemo(
    () => sortedLabelEntries(task.labels),
    [task.labels]
  );

  const handleAddTaskLabel = async (raw: string) => {
    const trimmed = raw.trim();
    if (!trimmed) return;
    const { specs, error } = applyLabelSpecsClient(task.labels ?? {}, trimmed);
    if (error) {
      notify(error, "error");
      return;
    }
    setSaving(true);
    try {
      const res = await updateTaskLabels(task.task_id, specs);
      onStateUpdate(res.state);
      setNewLabelInput("");
      setShowAddLabel(false);
      notify(res.message, "success");
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setSaving(false);
    }
  };

  const handleRemoveTaskLabel = async (key: string, value: string) => {
    setSaving(true);
    try {
      const res = await updateTaskLabels(task.task_id, [`-${key}:${value}`]);
      onStateUpdate(res.state);
      notify(`Removed label '${key}:${value}' from task ${task.task_id}`, "info");
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setSaving(false);
    }
  };

  const handleSave = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!prompt.trim()) {
      notify("Task prompt cannot be empty", "error");
      return;
    }

    setSaving(true);
    try {
      const res = await editTask(task.task_id, {
        title,
        prompt,
        branch,
        base,
        profile,
        model,
      });
      onStateUpdate(res.state);
      notify(`Saved changes to task ${task.task_id}`, "success");
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setSaving(false);
    }
  };

  const handleToggleHold = async () => {
    const nextHold = !task.hold;
    setSaving(true);
    try {
      const res = nextHold
        ? await holdTask(task.task_id)
        : await unholdTask(task.task_id);
      if (
        !nextHold &&
        !res.state.queued.some((t) => t.task_id === task.task_id)
      ) {
        onRunStarted(res.state, task.task_id);
      } else {
        onStateUpdate(res.state);
      }
      notify(
        res.message ||
          (nextHold
            ? `Held task ${task.task_id}`
            : `Unheld task ${task.task_id}`),
        "info"
      );
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setSaving(false);
    }
  };

  const handleRunNow = async () => {
    setSaving(true);
    try {
      if (isDirty) {
        await editTask(task.task_id, {
          title,
          prompt,
          branch,
          base,
          profile,
          model,
          hold: false,
          no_tick: true,
        });
      }
      const res = await runTaskNow(task.task_id);
      onRunStarted(res.state, task.task_id);
      notify(res.message, "success");
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setSaving(false);
    }
  };

  const handleCancel = async () => {
    setSaving(true);
    try {
      const res = await deleteTask(task.task_id);
      onStateUpdate(res.state);
      onDeleted();
      notify(res.message, "info");
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="detail-pane">
      <div className="mobile-back-bar">
        <button
          type="button"
          className="btn btn-secondary btn-sm mobile-back-btn"
          onClick={onBackToList}
        >
          ← Queue &amp; Runs
        </button>
      </div>
      <div className="detail-header">
        <div>
          <div className="detail-badges">
            <span className="status-badge badge-yellow">
              {task.hold ? "⏸ Queued Task" : "• Queued Task"}
            </span>
            {task.hold && (
              <span className="status-badge badge-orange">⏸ held</span>
            )}
            {task.last_error && (
              <span className="status-badge badge-red">⚠ Needs Fixing</span>
            )}
            {!task.hold && !task.last_error && task.blocked_reason && (
              <span
                className="status-badge badge-orange"
                title={task.blocked_reason}
              >
                ⏳ branch in use
              </span>
            )}
            <span className="mono-id">{task.task_id}</span>
            {isDirty && (
              <span className="badge badge-orange">Unsaved edits</span>
            )}
            {headerLabelEntries.length > 0 && (
              <div className="label-chips-row">
                {headerLabelEntries.map(([k, v]) => {
                  const spec = `${k}:${v}`;
                  const isActive =
                    activeFilter === spec || activeFilter === `${k}=${v}`;
                  return (
                    <span
                      key={spec}
                      className={`label-chip label-chip-editable ${
                        k === "feature" ? "label-chip-feature" : ""
                      } ${isActive ? "label-chip-active" : ""}`}
                    >
                      <button
                        type="button"
                        className="label-chip-filter-btn"
                        title={`Filter sidebar by ${spec}`}
                        onClick={() => onFilterLabel(spec)}
                      >
                        <span className="label-chip-key">{k}</span>
                        <span className="label-chip-sep">:</span>
                        <span className="label-chip-val">{v}</span>
                      </button>
                      <button
                        type="button"
                        className="label-chip-remove"
                        disabled={saving}
                        aria-label={`Remove label ${spec}`}
                        title={`Remove label ${spec}`}
                        onClick={() => void handleRemoveTaskLabel(k, v)}
                      >
                        ×
                      </button>
                    </span>
                  );
                })}
              </div>
            )}
            {showAddLabel ? (
              <form
                className="run-label-inline-form"
                onSubmit={(e) => {
                  e.preventDefault();
                  void handleAddTaskLabel(newLabelInput);
                }}
              >
                <LabelAutocompleteInput
                  className="input input-xs run-label-input"
                  autoFocus
                  disabled={saving}
                  ariaLabel="Add label to task"
                  placeholder="key:value…"
                  value={newLabelInput}
                  onChange={setNewLabelInput}
                  existingLabels={existingLabels}
                  onEscapeClose={() => {
                    setShowAddLabel(false);
                    setNewLabelInput("");
                  }}
                />
                <button
                  type="submit"
                  className="btn btn-primary btn-xs"
                  disabled={saving || !newLabelInput.trim()}
                >
                  Add
                </button>
                <button
                  type="button"
                  className="btn btn-ghost btn-xs"
                  disabled={saving}
                  onClick={() => {
                    setShowAddLabel(false);
                    setNewLabelInput("");
                  }}
                >
                  ×
                </button>
              </form>
            ) : (
              <button
                type="button"
                className="btn btn-secondary btn-xs"
                disabled={saving}
                onClick={() => setShowAddLabel(true)}
                title="Add a label to this task immediately"
              >
                + tag
              </button>
            )}
          </div>
          <h2 className="detail-title">
            {task.title || firstLine(task.prompt, 90)}
          </h2>
          <p className="muted-text">Created at {task.created_at}</p>
        </div>

        <div className="detail-actions">
          <button
            type="button"
            className="btn btn-secondary"
            disabled={saving}
            onClick={() => void handleToggleHold()}
            title={
              task.hold
                ? "Release hold so saisonnier tick can claim this task"
                : "Put this task on hold so workers skip it until unheld"
            }
          >
            {task.hold ? "▶ Unhold" : "⏸ Hold"}
          </button>
          <button
            type="button"
            className="btn btn-secondary"
            disabled={saving}
            onClick={handleRunNow}
            title="Prioritize this task, clear hold if set, and run saisonnier tick immediately"
          >
            ▶ Run Now
          </button>
          <button
            type="button"
            className="btn btn-danger"
            disabled={saving}
            onClick={handleCancel}
          >
            ✖ Cancel Task
          </button>
        </div>
      </div>

      {task.last_error && (
        <div className="task-error-banner" role="alert">
          <div className="task-error-banner-title">
            ⚠ Needs Fixing — task was placed on hold after failing to start:
          </div>
          <pre className="task-error-banner-body">{task.last_error}</pre>
        </div>
      )}

      {!task.last_error && task.blocked_reason && (
        <div className="task-warning-banner" role="status">
          <div className="task-warning-banner-title">
            ⏳ Waiting on branch — {task.blocked_reason}
          </div>
        </div>
      )}

      <form className="editor-form" onSubmit={handleSave}>
        <label className="form-field">
          <span>Title (optional)</span>
          <input
            type="text"
            className="input"
            placeholder="Optional short title (defaults to first line of prompt)…"
            value={title}
            onChange={(e) => setTitle(e.target.value)}
          />
        </label>

        <div className="form-grid">
          <label className="form-field">
            <span>Target Branch</span>
            <input
              type="text"
              className="input"
              placeholder={`Auto (${state.config.branch_template})`}
              value={branch}
              onChange={(e) => setBranch(e.target.value)}
            />
          </label>

          <label className="form-field">
            <span>Base Ref</span>
            <input
              type="text"
              className="input"
              placeholder={`Default (${state.config.base ?? "origin/main"})`}
              value={base}
              onChange={(e) => setBase(e.target.value)}
            />
          </label>

          <label className="form-field">
            <span>Agent Profile</span>
            <select
              className="input"
              value={profile}
              onChange={(e) => setProfile(e.target.value)}
            >
              <option value="" disabled={!state.config.default_profile}>
                {state.config.default_profile
                  ? `Default (${state.config.default_profile})`
                  : "Default (unset)"}
              </option>
              {profile &&
                !state.config.profiles.some((p) => p.name === profile) && (
                  <option value={profile}>{profile} (unknown)</option>
                )}
              {state.config.profiles.map((p) => (
                <option key={p.name} value={p.name}>
                  {p.name}
                </option>
              ))}
            </select>
          </label>

          <label className="form-field">
            <span>Model Override</span>
            <input
              type="text"
              className="input"
              placeholder={
                task.effective_model
                  ? `Default (${task.effective_model})`
                  : "Agent default model"
              }
              value={model}
              onChange={(e) => setModel(e.target.value)}
            />
          </label>
        </div>

        <label className="form-field prompt-field">
          <div className="field-label-row">
            <span>Task Prompt (Markdown)</span>
            <span className="muted-text">{prompt.length} chars</span>
          </div>
          <textarea
            className="textarea prompt-textarea"
            rows={14}
            value={prompt}
            onChange={(e) => setPrompt(e.target.value)}
            placeholder="Describe the autonomous task for saisonnier…"
          />
        </label>

        <div className="form-footer">
          <button
            type="button"
            className="btn btn-ghost"
            disabled={!isDirty || saving}
            onClick={() => {
              setTitle(task.title ?? "");
              setPrompt(task.prompt);
              setBranch(task.branch ?? "");
              setBase(task.base ?? "");
              setProfile(task.profile ?? "");
              setModel(task.model ?? "");
            }}
          >
            Reset Changes
          </button>
          <button
            type="submit"
            className="btn btn-primary"
            disabled={!isDirty || saving}
          >
            {saving ? "Saving…" : "💾 Save Task"}
          </button>
        </div>
      </form>
    </div>
  );
}

/* ============================================================================
 * Run Inspector (Review, Logs, Diff, Lifecycle & Resume)
 * ========================================================================== */

interface RunInspectorProps {
  runId: string;
  detail: RunDetailResponse | null;
  loading: boolean;
  state: AppStateResponse | null;
  existingLabels: Record<string, string[]>;
  activeParcelle: ParcelleEntry | null;
  activeFilter: string;
  onFilterLabel: (spec: string) => void;
  onStateUpdate: (state: AppStateResponse) => void;
  onReceiptUpdated: (receipt: RunReceipt) => void;
  onRefreshDetail: () => void;
  onSelectTask: (taskId: string) => void;
  onRemoved: () => void;
  onBackToList: () => void;
  notify: (msg: string, tone?: "success" | "error" | "info") => void;
}

interface ResumeResultData {
  mode: string;
  message: string;
  tmux_session?: string;
  attach_command?: string;
  cep?: string;
}

function ResumeResultBox({
  result,
  activeParcelle,
  busy,
  onCopy,
  onReleaseWorktree,
}: {
  result: ResumeResultData;
  activeParcelle: ParcelleEntry | null;
  busy: boolean;
  onCopy: (text: string, label: string) => void;
  onReleaseWorktree: (cepName: string) => void;
}): React.ReactElement {
  const formattedAttachCommand = result.attach_command
    ? formatParcelleCliCommand(result.attach_command, activeParcelle)
    : undefined;
  return (
    <div className="resume-result-box">
      <div className="resume-result-header">
        <strong>✔ {result.message}</strong>
        {result.cep && <span className="cep-tag">🌿 {result.cep}</span>}
      </div>
      {formattedAttachCommand && (
        <>
          <div className="resume-step">
            <span className="resume-step-label">
              <strong>1. Attach in terminal:</strong>
            </span>
            <div className="cli-copy-row">
              <code>{formattedAttachCommand}</code>
              <button
                type="button"
                className="btn btn-xs btn-secondary"
                onClick={() =>
                  onCopy(formattedAttachCommand, "tmux attach command")
                }
              >
                Copy
              </button>
            </div>
          </div>
          <ul className="resume-tips">
            <li>
              <strong>Detach (keep session running in background):</strong> type{" "}
              <code>/detach</code>, press <code>Ctrl-\</code>, or run{" "}
              <code>saisonnier detach</code>
            </li>
            <li>
              <strong>Exit agent &amp; release cep worktree:</strong> press{" "}
              <code>Ctrl-d</code> (or <code>/exit</code> / <code>/quit</code>)
              inside the agent
            </li>
          </ul>
        </>
      )}
      {result.cep && (
        <div className="resume-step">
          <span className="resume-step-label">
            <strong>
              {result.attach_command ? "2. " : ""}Clean <code>/exit</code>{" "}
              releases <code>{result.cep}</code> automatically (or run{" "}
              <code>cep release {result.cep}</code> manually if needed):
            </strong>
          </span>
          <div className="cli-copy-row">
            <code>cep release {result.cep}</code>
            <div className="cli-copy-actions">
              <button
                type="button"
                className="btn btn-xs btn-secondary"
                onClick={() =>
                  onCopy(`cep release ${result.cep}`, "cep release command")
                }
              >
                Copy
              </button>
              <button
                type="button"
                className="btn btn-xs btn-secondary"
                disabled={busy}
                onClick={() => onReleaseWorktree(result.cep!)}
              >
                🔓 Release {result.cep}
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}

function formatTurnProvenance(turn: RunTurn | null | undefined): string | null {
  if (!turn) return null;
  const parts: string[] = [];
  if (turn.host_key) parts.push(turn.host_key);
  if (turn.repo_key) parts.push(turn.repo_key);
  if (turn.parcelle) parts.push(turn.parcelle);
  return parts.length > 0 ? parts.join(" • ") : null;
}

function RunInspector({
  runId,
  detail,
  loading,
  state,
  existingLabels,
  activeParcelle,
  activeFilter,
  onFilterLabel,
  onStateUpdate,
  onReceiptUpdated,
  onRefreshDetail,
  onSelectTask,
  onRemoved,
  onBackToList,
  notify,
}: RunInspectorProps): React.ReactElement {
  const [activeTab, setActiveTab] = useState<
    "review" | "logs" | "prompt" | "resume"
  >(() => {
    const params = new URLSearchParams(window.location.search);
    const t = params.get("tab");
    if (t === "logs" || t === "prompt" || t === "resume") return t;
    return "review";
  });
  const [busy, setBusy] = useState<boolean>(false);
  const [followUpPrompt, setFollowUpPrompt] = useState<string>("");
  const [resumeModel, setResumeModel] = useState<string>("");
  const [branchAction, setBranchAction] = useState<ResumeBranchAction | "">("");
  const [newBranchName, setNewBranchName] = useState<string>("");
  const [labelInput, setLabelInput] = useState<string>("");
  const [editingTitle, setEditingTitle] = useState<boolean>(false);
  const [titleDraft, setTitleDraft] = useState<string>("");
  const [summaryExpanded, setSummaryExpanded] = useState<boolean>(true);
  const [subagentOpenOverrides, setSubagentOpenOverrides] = useState<
    Record<string, boolean>
  >({});
  const [selectedTurn, setSelectedTurn] = useState<
    "all" | "followup" | number
  >("all");
  const [lastResumeResult, setLastResumeResult] =
    useState<ResumeResultData | null>(null);
  const mergedExistingLabels = useMemo(
    () => mergeExistingLabels(existingLabels, detail?.receipt.labels),
    [existingLabels, detail?.receipt.labels]
  );
  const logSegments = useMemo(() => {
    const activeTurn =
      typeof selectedTurn === "number"
        ? (detail?.turns ?? []).find((t) => t.index === selectedTurn) ?? null
        : null;
    const log = activeTurn ? activeTurn.log : detail?.log ?? "";
    return parseLogSegments(log);
  }, [detail?.log, detail?.turns, selectedTurn]);

  useEffect(() => {
    setSummaryExpanded(true);
    setSelectedTurn("all");
  }, [runId]);

  useEffect(() => {
    if (!detail) return;
    if (selectedTurn === "followup" && !detail.pending_task) {
      setSelectedTurn("all");
    } else if (
      typeof selectedTurn === "number" &&
      !(detail.turns ?? []).some((t) => t.index === selectedTurn)
    ) {
      setSelectedTurn("all");
    }
  }, [detail, selectedTurn]);

  useEffect(() => {
    setEditingTitle(false);
    setTitleDraft(detail?.receipt.title ?? "");
  }, [runId, detail?.receipt.title]);

  useEffect(() => {
    setLastResumeResult(null);
    setFollowUpPrompt("");
    setLabelInput("");
    setNewBranchName("");
    setResumeModel(detail?.receipt.model ?? "");
    if (detail && !detail.branch_exists) {
      setBranchAction("recreate");
    } else if (detail && detail.branch_checked_out_in) {
      setBranchAction(
        detail.branch_holder_can_detach ? "detach_holder" : "detach"
      );
    } else {
      setBranchAction("");
    }
    if (detail?.receipt.status === "running") {
      setActiveTab((prev) => (prev === "resume" ? "review" : prev));
    }
  }, [
    runId,
    detail?.receipt.model,
    detail?.receipt.status,
    detail?.branch_exists,
    detail?.branch_checked_out_in,
    detail?.branch_holder_can_detach,
  ]);

  if (loading && !detail) {
    return (
      <div className="detail-pane">
        <div className="mobile-back-bar">
          <button
            type="button"
            className="btn btn-secondary btn-sm mobile-back-btn"
            onClick={onBackToList}
          >
            ← Queue &amp; Runs
          </button>
        </div>
        <div className="empty-inspector">
          <div className="spinner" />
          <p>Loading run {runId}…</p>
        </div>
      </div>
    );
  }

  if (!detail) {
    return (
      <div className="detail-pane">
        <div className="mobile-back-bar">
          <button
            type="button"
            className="btn btn-secondary btn-sm mobile-back-btn"
            onClick={onBackToList}
          >
            ← Queue &amp; Runs
          </button>
        </div>
        <div className="empty-inspector">
          <p>Run {runId} not found.</p>
        </div>
      </div>
    );
  }

  const { receipt } = detail;
  const meta = statusMeta(receipt.status);
  const isRunning = receipt.status === "running";
  const labelEntries = sortedLabelEntries(receipt.labels);
  const prEntries = parsePrEntries(receipt.pr_urls);
  const turns: TurnDetailView[] = detail.turns ?? [];
  const pendingTask: QueuedTask | null = detail.pending_task ?? null;
  const activeTurnDetail: TurnDetailView | null =
    typeof selectedTurn === "number"
      ? turns.find((t) => t.index === selectedTurn) ?? null
      : null;
  const metadataTurn: RunTurn | null =
    activeTurnDetail?.turn ??
    turns[turns.length - 1]?.turn ??
    receipt.turns?.[receipt.turns.length - 1] ??
    null;
  const activeTurnProvenance = formatTurnProvenance(activeTurnDetail?.turn);
  const displayedCommits = activeTurnDetail
    ? activeTurnDetail.commits
    : detail.commits;
  const displayedDiffStat = activeTurnDetail
    ? activeTurnDetail.diff_stat
    : detail.diff_stat;
  const displayedDiff = activeTurnDetail ? activeTurnDetail.diff : detail.diff;
  const displayedLog = activeTurnDetail ? activeTurnDetail.log : detail.log;
  const displayedLogPath = activeTurnDetail
    ? activeTurnDetail.turn.log_path
    : receipt.log_path;
  const displayedStartSha = activeTurnDetail
    ? activeTurnDetail.turn.start_sha
    : receipt.start_sha;
  const displayedEndSha = activeTurnDetail
    ? activeTurnDetail.turn.end_sha
    : receipt.end_sha;
  const displayedSummary = activeTurnDetail
    ? activeTurnDetail.turn.summary
    : receipt.summary;

  const handleSaveRunTitle = async (
    e?: React.FormEvent,
    overrideDraft?: string
  ) => {
    if (e) e.preventDefault();
    const rawTitle = (overrideDraft ?? titleDraft).trim();
    setBusy(true);
    try {
      const res = await updateRunTitle(receipt.run_id, rawTitle);
      onStateUpdate(res.state);
      onReceiptUpdated(res.receipt);
      setEditingTitle(false);
      setTitleDraft(res.receipt.title ?? "");
      notify(
        res.receipt.title
          ? `Updated title on run ${receipt.run_id}`
          : `Cleared custom title on run ${receipt.run_id}`,
        "success"
      );
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setBusy(false);
    }
  };

  const handleAddRunLabel = async (raw: string) => {
    const trimmed = raw.trim();
    if (!trimmed) return;
    const { specs, error } = applyLabelSpecsClient(
      receipt.labels ?? {},
      trimmed
    );
    if (error) {
      notify(error, "error");
      return;
    }
    setBusy(true);
    try {
      const res = await updateRunLabels(receipt.run_id, { specs });
      onStateUpdate(res.state);
      onReceiptUpdated(res.receipt);
      setLabelInput("");
      notify(res.message, "success");
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setBusy(false);
    }
  };

  const handleRemoveRunLabel = async (key: string, value: string) => {
    setBusy(true);
    try {
      const res = await updateRunLabels(receipt.run_id, {
        specs: [`-${key}:${value}`],
      });
      onStateUpdate(res.state);
      onReceiptUpdated(res.receipt);
      notify(`Removed label '${key}:${value}' from run ${receipt.run_id}`, "info");
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setBusy(false);
    }
  };

  const handleHoldRun = async (now = false) => {
    setBusy(true);
    try {
      const res = await holdRun(receipt.run_id, { now });
      onStateUpdate(res.state);
      const heldTask = res.state.queued.find(
        (t) =>
          t.paused_from_run === receipt.run_id ||
          t.continue_from === receipt.run_id
      );
      if (heldTask) {
        onSelectTask(heldTask.task_id);
      } else {
        onRefreshDetail();
      }
      notify(res.message, "info");
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setBusy(false);
    }
  };

  const handleTogglePendingTaskHold = async () => {
    if (!pendingTask) return;
    const nextHold = !pendingTask.hold;
    setBusy(true);
    try {
      const res = nextHold
        ? await holdTask(pendingTask.task_id)
        : await unholdTask(pendingTask.task_id);
      onStateUpdate(res.state);
      onRefreshDetail();
      notify(
        res.message ||
          (nextHold
            ? `Held follow-up task ${pendingTask.task_id}`
            : `Unheld follow-up task ${pendingTask.task_id}`),
        "info"
      );
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setBusy(false);
    }
  };

  const handleRunPendingTaskNow = async () => {
    if (!pendingTask) return;
    setBusy(true);
    try {
      const res = await runTaskNow(pendingTask.task_id);
      onStateUpdate(res.state);
      onRefreshDetail();
      notify(res.message, "success");
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setBusy(false);
    }
  };

  const handleCancelPendingTask = async () => {
    if (!pendingTask) return;
    setBusy(true);
    try {
      const res = await deleteTask(pendingTask.task_id);
      onStateUpdate(res.state);
      onRefreshDetail();
      notify(res.message, "info");
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setBusy(false);
    }
  };

  const handleStopRun = async (release: boolean) => {
    setBusy(true);
    try {
      const res = await cancelRun(receipt.run_id, release);
      onStateUpdate(res.state);
      onRefreshDetail();
      notify(res.message, "info");
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setBusy(false);
    }
  };

  const handleCleanRun = async (dirty = false) => {
    if (
      dirty &&
      !window.confirm(
        `Run '${receipt.run_id}' left worktree '${receipt.cep}' with uncommitted changes. Clean and force-release it anyway?`
      )
    ) {
      return;
    }
    setBusy(true);
    try {
      const res = await cleanRuns({ ids: [receipt.run_id], force: dirty });
      onStateUpdate(res.state);
      onRemoved();
      notify(`Cleaned run ${receipt.run_id}`, "success");
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setBusy(false);
    }
  };

  const handleToggleSeen = async () => {
    try {
      const res = await setRunSeen(receipt.run_id, !receipt.seen);
      onStateUpdate(res.state);
      onRefreshDetail();
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    }
  };

  const effectiveBranchAction: ResumeBranchAction | undefined = branchAction
    ? branchAction
    : !detail.branch_exists
    ? "recreate"
    : detail.branch_checked_out_in
    ? detail.branch_holder_can_detach
      ? "detach_holder"
      : "detach"
    : undefined;

  let cliBranchFlags = "";
  if (effectiveBranchAction === "recreate") {
    cliBranchFlags = " --recreate-branch";
  } else if (effectiveBranchAction === "detach") {
    cliBranchFlags = " --detach";
  } else if (effectiveBranchAction === "new_branch") {
    cliBranchFlags = ` -b ${newBranchName.trim() || "<new-branch>"}`;
  }
  const cliModelFlag =
    resumeModel.trim() && resumeModel !== receipt.model
      ? ` -m ${resumeModel.trim()}`
      : "";
  const effectiveCliCommand = formatParcelleCliCommand(
    `${detail.resume_cli_command}${cliBranchFlags}${cliModelFlag}`,
    activeParcelle
  );
  const logsTurnFlag = activeTurnDetail
    ? `--turn ${activeTurnDetail.index} `
    : "";
  const logsFollowFlag =
    isRunning &&
    (!activeTurnDetail || activeTurnDetail.index === turns.length)
      ? "-f "
      : "";
  const logsCliCommand = formatParcelleCliCommand(
    `saisonnier logs ${logsFollowFlag}${logsTurnFlag}${receipt.cep}`,
    activeParcelle
  );

  const handleTriggerResume = async (
    mode: "auto" | "followup",
    promptOverride?: string
  ) => {
    if (
      mode === "auto" &&
      effectiveBranchAction === "new_branch" &&
      !newBranchName.trim()
    ) {
      setActiveTab("resume");
      notify("Enter a new branch name to resume", "error");
      return;
    }
    const effectiveFollowUpPrompt =
      mode === "followup"
        ? (promptOverride ?? followUpPrompt).trim()
        : undefined;
    setBusy(true);
    try {
      const res = await resumeRun(receipt.run_id, {
        mode,
        model: resumeModel.trim() || undefined,
        branch_action: mode === "auto" ? effectiveBranchAction : undefined,
        new_branch:
          mode === "auto" && effectiveBranchAction === "new_branch"
            ? newBranchName.trim()
            : undefined,
        follow_up_prompt: effectiveFollowUpPrompt,
      });
      onStateUpdate(res.state);
      setLastResumeResult(res);
      if (mode === "followup") {
        setFollowUpPrompt("");
      }
      onRefreshDetail();
      notify(res.message, "success");
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setBusy(false);
    }
  };

  const handleReleaseWorktree = async (
    cepName: string,
    force = false,
    keepBranch = false
  ) => {
    setBusy(true);
    try {
      const res = await releaseWorktree(cepName, {
        force,
        keep_branch: keepBranch,
        no_tick: false,
      });
      onStateUpdate(res.state);
      onRefreshDetail();
      notify(res.message, "success");
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setBusy(false);
    }
  };

  const copyText = (text: string, label: string) => {
    void navigator.clipboard.writeText(text);
    notify(`Copied ${label} to clipboard`, "info");
  };

  return (
    <div className="detail-pane">
      <div className="mobile-back-bar">
        <button
          type="button"
          className="btn btn-secondary btn-sm mobile-back-btn"
          onClick={onBackToList}
        >
          ← Queue &amp; Runs
        </button>
      </div>
      {/* Header */}
      <div className="detail-header">
        <div className="detail-header-main">
          <div className="detail-badges">
            <span className={`status-badge badge-${meta.tone}`}>
              {detail.marker ?? meta.badge} {meta.label}
            </span>
            {isRunning && (
              <span
                className={`badge ${
                  detail.attached ? "badge-cyan" : "badge-grey"
                }`}
              >
                {detail.attached ? "👀 attached" : "detached"}
              </span>
            )}
            {isRunning && receipt.pause_requested && (
              <span className="badge badge-yellow">⏸ pause requested</span>
            )}
            <span className="cep-tag">
              🌿 {receipt.cep}
              {detail.cep_held ? " (held 🔒)" : ""}
            </span>
            <code className="branch-pill">{receipt.branch}</code>
            {turns.length > 1 && (
              <span className="count-pill turn-count-pill turn-count-badge">
                {turns.length} turns
              </span>
            )}
            {renderPendingFollowupBadge(pendingTask)}
            {prEntries.map(({ url: prUrl, number }) => (
              <PrTagPill
                key={prUrl}
                prUrl={prUrl}
                number={number}
                onCopy={copyText}
              />
            ))}
            <span className="profile-tag">
              {receipt.profile}
              {receipt.model ? `:${receipt.model}` : ""}
            </span>
            <span className="duration-tag">⏱ {detail.duration_label}</span>
          </div>
          <div className="detail-title-row">
            {editingTitle ? (
              <form
                className="detail-title-edit-form"
                onSubmit={(e) => void handleSaveRunTitle(e)}
              >
                <input
                  type="text"
                  className="input detail-title-input"
                  autoFocus
                  disabled={busy}
                  aria-label="Edit run title"
                  placeholder={
                    firstLine(detail.prompt, 100) ||
                    "Optional short title (empty resets to prompt)…"
                  }
                  value={titleDraft}
                  onChange={(e) => setTitleDraft(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === "Escape") {
                      e.preventDefault();
                      setEditingTitle(false);
                      setTitleDraft(receipt.title ?? "");
                    }
                  }}
                />
                <button
                  type="submit"
                  className="btn btn-primary btn-xs"
                  disabled={busy}
                >
                  Save
                </button>
                {receipt.title && (
                  <button
                    type="button"
                    className="btn btn-secondary btn-xs"
                    disabled={busy}
                    onClick={() => void handleSaveRunTitle(undefined, "")}
                    title="Clear custom title to fall back to prompt"
                  >
                    Clear
                  </button>
                )}
                <button
                  type="button"
                  className="btn btn-ghost btn-xs"
                  disabled={busy}
                  onClick={() => {
                    setEditingTitle(false);
                    setTitleDraft(receipt.title ?? "");
                  }}
                >
                  Cancel
                </button>
              </form>
            ) : (
              <>
                <h2 className="detail-title">
                  {receipt.title ||
                    firstLine(detail.prompt, 100) ||
                    (receipt.summary ? firstLine(receipt.summary, 100) : "") ||
                    receipt.branch}
                </h2>
                <button
                  type="button"
                  className="btn btn-ghost btn-xs detail-title-edit-btn"
                  disabled={busy}
                  onClick={() => {
                    setTitleDraft(receipt.title ?? "");
                    setEditingTitle(true);
                  }}
                  title="Edit run title"
                  aria-label="Edit run title"
                >
                  ✎ Edit title
                </button>
              </>
            )}
          </div>
          <div className="detail-submeta">
            <span>
              Run ID: <code>{receipt.run_id}</code>
            </span>
            <span>•</span>
            <span>Started: {receipt.started_at}</span>
            {receipt.finished_at && (
              <>
                <span>•</span>
                <span>Finished: {receipt.finished_at}</span>
              </>
            )}
            {receipt.exit_code !== null && (
              <>
                <span>•</span>
                <span>Exit code: {receipt.exit_code}</span>
              </>
            )}
          </div>

          {/* Inline Run Labels Bar (view, filter, add, remove) */}
          <div className="run-labels-bar">
            <span className="run-labels-title">🏷 Labels:</span>
            {labelEntries.length === 0 ? (
              <span className="muted-text">(none)</span>
            ) : (
              <div className="label-chips-row">
                {labelEntries.map(([k, v]) => {
                  const spec = `${k}:${v}`;
                  const isActive =
                    activeFilter === spec || activeFilter === `${k}=${v}`;
                  return (
                    <span
                      key={spec}
                      className={`label-chip label-chip-editable ${
                        k === "feature" ? "label-chip-feature" : ""
                      } ${isActive ? "label-chip-active" : ""}`}
                    >
                      <button
                        type="button"
                        className="label-chip-filter-btn"
                        title={`Filter sidebar by ${spec}`}
                        onClick={() => onFilterLabel(spec)}
                      >
                        <span className="label-chip-key">{k}</span>
                        <span className="label-chip-sep">:</span>
                        <span className="label-chip-val">{v}</span>
                      </button>
                      <button
                        type="button"
                        className="label-chip-remove"
                        disabled={busy}
                        aria-label={`Remove label ${spec}`}
                        title={`Remove label ${spec}`}
                        onClick={() => void handleRemoveRunLabel(k, v)}
                      >
                        ×
                      </button>
                    </span>
                  );
                })}
              </div>
            )}
            <form
              className="run-label-inline-form"
              onSubmit={(e) => {
                e.preventDefault();
                void handleAddRunLabel(labelInput);
              }}
            >
              <LabelAutocompleteInput
                className="input input-xs run-label-input"
                disabled={busy}
                ariaLabel="Add label to run"
                placeholder="Add key:value…"
                value={labelInput}
                onChange={setLabelInput}
                existingLabels={mergedExistingLabels}
              />
              <button
                type="submit"
                className="btn btn-secondary btn-xs"
                disabled={busy || !labelInput.trim()}
              >
                + Label
              </button>
            </form>
          </div>
        </div>

        <div className="detail-actions">
          {isRunning ? (
            <>
              <button
                type="button"
                className="btn btn-secondary"
                disabled={busy}
                onClick={() =>
                  void handleHoldRun(Boolean(receipt.pause_requested))
                }
                title={
                  receipt.pause_requested
                    ? "Pause already requested; click to interrupt immediately and release the cep back to the pool"
                    : "Pause the worker at the next checkpoint (or after timeout), snapshot uncommitted changes, and release the cep back to the pool"
                }
              >
                {receipt.pause_requested
                  ? "⏸ Hold Immediately & Release Cep"
                  : "⏸ Hold & Release Cep"}
              </button>
              {!receipt.pause_requested && (
                <button
                  type="button"
                  className="btn btn-ghost btn-sm"
                  disabled={busy}
                  onClick={() => void handleHoldRun(true)}
                  title="Interrupt the worker immediately, snapshot uncommitted changes, and release the cep back to the pool"
                >
                  ⏸ Hold Now
                </button>
              )}
              <button
                type="button"
                className="btn btn-secondary"
                disabled={busy}
                onClick={() => void handleStopRun(false)}
              >
                ⏹ Stop Worker
              </button>
              <button
                type="button"
                className="btn btn-danger"
                disabled={busy}
                onClick={() => void handleStopRun(true)}
                title="Stop the worker and release the cep back to the pool if clean"
              >
                ⏹ Stop &amp; Release Cep
              </button>
            </>
          ) : (
            <>
              <button
                type="button"
                className="btn btn-ghost btn-sm"
                onClick={handleToggleSeen}
              >
                {receipt.seen ? "Mark Unread ✨" : "✔ Reviewed"}
              </button>
              <button
                type="button"
                className="btn btn-primary"
                disabled={!detail.can_resume || busy}
                onClick={() => {
                  setActiveTab("resume");
                  void handleTriggerResume("auto");
                }}
                title="Claim or reuse a cep and resume this finished task session"
              >
                🔄 Resume Task
              </button>
              <button
                type="button"
                className="btn btn-secondary"
                disabled={busy}
                onClick={() =>
                  void handleCleanRun(receipt.status === "dirty")
                }
                title="Remove this run receipt and release any held cep"
              >
                🧹 Clean Run
              </button>
            </>
          )}
        </div>
      </div>

      {/* Turn Selector Bar & Pending Follow-up Banner */}
      {(turns.length > 1 || Boolean(pendingTask)) && (
        <div
          className="turn-selector-bar"
          role="group"
          aria-label="Session turns"
        >
          <span className="turn-selector-label">Turns:</span>
          <button
            type="button"
            className={`turn-selector-pill ${
              selectedTurn === "all" ? "turn-selector-pill-active" : ""
            }`}
            aria-pressed={selectedTurn === "all"}
            onClick={() => setSelectedTurn("all")}
          >
            All Turns (Cumulative)
          </button>
          {turns.map((t) => {
            const turnMeta = statusMeta(t.turn.status);
            const isActive = selectedTurn === t.index;
            const turnProvenance = formatTurnProvenance(t.turn);
            return (
              <button
                key={t.turn.turn_id}
                type="button"
                className={`turn-selector-pill ${
                  isActive ? "turn-selector-pill-active" : ""
                }`}
                aria-pressed={isActive}
                title={`Turn ${t.index} (${t.turn.kind} • ${turnMeta.label} • ${
                  t.duration_label
                }${turnProvenance ? ` • ${turnProvenance}` : ""})`}
                onClick={() => setSelectedTurn(t.index)}
              >
                <span>{turnMeta.badge}</span>
                <span>Turn {t.index}</span>
                <span className="turn-pill-meta">
                  ({t.commits.length}c • {t.duration_label}
                  {turnProvenance ? ` • ${turnProvenance}` : ""})
                </span>
              </button>
            );
          })}
          {pendingTask && (
            <button
              type="button"
              className={`turn-selector-pill turn-selector-pill-followup ${
                selectedTurn === "followup" ? "turn-selector-pill-active" : ""
              }`}
              aria-pressed={selectedTurn === "followup"}
              onClick={() => setSelectedTurn("followup")}
            >
              <span>
                {pendingTask.last_error
                  ? "⚠"
                  : pendingTask.hold
                  ? "⏸"
                  : "•"}
              </span>
              <span>Queued Follow-up</span>
            </button>
          )}
        </div>
      )}

      {pendingTask && (
        <div
          className={`pending-followup-banner ${
            selectedTurn === "followup"
              ? "pending-followup-banner-focused"
              : ""
          }`}
        >
          <div className="pending-followup-main">
            <div className="pending-followup-header">
              {renderPendingFollowupBadge(pendingTask)}
              <code className="mono-id">{pendingTask.task_id}</code>
              {pendingTask.paused_from_run && (
                <span className="badge badge-grey">held checkpoint</span>
              )}
            </div>
            {pendingTask.last_error && (
              <pre className="pending-followup-error">
                {pendingTask.last_error}
              </pre>
            )}
            {!pendingTask.last_error && pendingTask.blocked_reason && (
              <pre className="pending-followup-warning">
                ⏳ Waiting on branch — {pendingTask.blocked_reason}
              </pre>
            )}
            {selectedTurn === "followup" ? (
              <pre className="code-block pending-followup-prompt">
                {renderLinkedText(pendingTask.prompt)}
              </pre>
            ) : (
              <p className="pending-followup-preview">
                {firstLine(pendingTask.prompt, 120)}
              </p>
            )}
          </div>
          <div className="pending-followup-actions">
            <button
              type="button"
              className="btn btn-xs btn-secondary"
              disabled={busy}
              onClick={() => onSelectTask(pendingTask.task_id)}
              title="Open follow-up task editor"
            >
              ✎ Edit
            </button>
            <button
              type="button"
              className="btn btn-xs btn-secondary"
              disabled={busy}
              onClick={() => void handleTogglePendingTaskHold()}
              title={
                pendingTask.hold
                  ? "Release hold so saisonnier tick can claim this follow-up"
                  : "Put this follow-up on hold"
              }
            >
              {pendingTask.hold ? "▶ Unhold" : "⏸ Hold"}
            </button>
            <button
              type="button"
              className="btn btn-xs btn-primary"
              disabled={busy}
              onClick={() => void handleRunPendingTaskNow()}
              title="Prioritize this follow-up and run saisonnier tick immediately"
            >
              ▶ Run Now
            </button>
            <button
              type="button"
              className="btn btn-xs btn-danger"
              disabled={busy}
              onClick={() => void handleCancelPendingTask()}
              title="Cancel this queued follow-up task"
            >
              ✖ Cancel
            </button>
          </div>
        </div>
      )}

      {/* Navigation Tabs */}
      <div className="tabs-bar" role="tablist">
        <button
          type="button"
          role="tab"
          aria-selected={activeTab === "review"}
          className={`tab-btn ${activeTab === "review" ? "tab-active" : ""}`}
          onClick={() => setActiveTab("review")}
        >
          🔍 Review &amp; Diff ({displayedCommits.length} commit
          {displayedCommits.length === 1 ? "" : "s"})
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={activeTab === "logs"}
          className={`tab-btn ${activeTab === "logs" ? "tab-active" : ""}`}
          onClick={() => setActiveTab("logs")}
        >
          📜 Output Logs
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={activeTab === "prompt"}
          className={`tab-btn ${activeTab === "prompt" ? "tab-active" : ""}`}
          onClick={() => setActiveTab("prompt")}
        >
          📝 Prompt &amp; Receipt
        </button>
        {!isRunning && (
          <button
            type="button"
            role="tab"
            aria-selected={activeTab === "resume"}
            className={`tab-btn ${activeTab === "resume" ? "tab-active" : ""}`}
            onClick={() => setActiveTab("resume")}
          >
            🔄 Resume &amp; Follow-up
          </button>
        )}
      </div>

      {/* Tab Content */}
      <div className="tab-content" role="tabpanel">
        {activeTab === "review" && (
          <div className="review-tab">
            {displayedSummary && (
              <div
                className={`summary-card ${
                  summaryExpanded ? "summary-expanded" : "summary-collapsed"
                }`}
              >
                <button
                  type="button"
                  className="summary-toggle"
                  aria-expanded={summaryExpanded}
                  onClick={() => setSummaryExpanded((prev) => !prev)}
                >
                  <span className="summary-chevron" aria-hidden="true">
                    {summaryExpanded ? "▾" : "▸"}
                  </span>
                  <span className="summary-label">
                    {activeTurnDetail
                      ? `Turn ${activeTurnDetail.index} Summary`
                      : "Worker Summary"}
                  </span>
                  {!summaryExpanded && (
                    <span className="summary-preview">
                      {firstLine(displayedSummary, 90)}
                    </span>
                  )}
                </button>
                {summaryExpanded && (
                  <p className="summary-body">
                    {renderLinkedText(displayedSummary)}
                  </p>
                )}
              </div>
            )}

            {/* Quick Resume Callout for finished runs */}
            {!isRunning && (
              <div className="resume-banner">
                <div>
                  <strong>Want to iterate on this finished task?</strong>
                  <p className="muted-text">
                    Resume the saved session ({receipt.session_id.slice(0, 8)}…)
                    in worktree <code>{receipt.cep}</code> on branch{" "}
                    <code>{receipt.branch}</code> or queue a follow-up prompt.
                  </p>
                  {!detail.branch_exists && (
                    <p className="branch-warning-inline">
                      ⚠️ Branch <code>{receipt.branch}</code> was deleted
                      locally (will{" "}
                      {effectiveBranchAction === "detach"
                        ? `resume on detached HEAD at ${shortSha(
                            receipt.end_sha ?? receipt.start_sha
                          )}`
                        : effectiveBranchAction === "new_branch"
                        ? `create branch '${newBranchName.trim() || "…"}'`
                        : `recreate '${receipt.branch}' at ${shortSha(
                            receipt.end_sha ?? receipt.start_sha
                          )}`}
                      ).
                    </p>
                  )}
                  {detail.branch_exists && detail.branch_checked_out_in && (
                    <p className="branch-warning-inline">
                      ⚠️ Branch <code>{receipt.branch}</code> is checked out in
                      worktree <code>{detail.branch_checked_out_in}</code>{" "}
                      (will{" "}
                      {effectiveBranchAction === "detach_holder"
                        ? `detach '${detail.branch_checked_out_in}' and check out '${receipt.branch}'`
                        : effectiveBranchAction === "new_branch"
                        ? `create branch '${newBranchName.trim() || "…"}'`
                        : "resume on detached HEAD"}
                      ).
                    </p>
                  )}
                </div>
                <div className="resume-banner-actions">
                  <button
                    type="button"
                    className="btn btn-primary btn-sm"
                    disabled={busy || !detail.can_resume}
                    onClick={() => void handleTriggerResume("auto")}
                  >
                    🔄 Trigger Resume Now
                  </button>
                  <button
                    type="button"
                    className="btn btn-secondary btn-sm"
                    onClick={() => setActiveTab("resume")}
                  >
                    Configure / Follow-up…
                  </button>
                </div>
              </div>
            )}

            {lastResumeResult && (
              <ResumeResultBox
                result={lastResumeResult}
                activeParcelle={activeParcelle}
                busy={busy}
                onCopy={copyText}
                onReleaseWorktree={(cepName) =>
                  void handleReleaseWorktree(cepName, false, false)
                }
              />
            )}

            {!isRunning && (
              <div className="panel-card">
                <div className="panel-card-header">
                  <h3>
                    Continue / Retry on <code>{receipt.branch}</code>
                  </h3>
                  {(receipt.status === "failed" ||
                    receipt.status === "crashed") && (
                    <button
                      type="button"
                      className="btn btn-xs btn-secondary"
                      disabled={busy}
                      onClick={() =>
                        void handleTriggerResume(
                          "followup",
                          followUpPrompt.trim() ||
                            "Investigate the failure from the previous turn, fix the issue, and complete the task."
                        )
                      }
                    >
                      🔁 Retry failed turn
                    </button>
                  )}
                </div>
                <label className="form-field">
                  <textarea
                    className="textarea"
                    rows={3}
                    aria-label={`Follow-up prompt for ${receipt.branch}`}
                    placeholder="Send a follow-up prompt to continue working on this branch…"
                    value={followUpPrompt}
                    onChange={(e) => setFollowUpPrompt(e.target.value)}
                  />
                </label>
                <div className="form-footer">
                  <button
                    type="button"
                    className="btn btn-primary btn-sm"
                    disabled={busy || !followUpPrompt.trim()}
                    onClick={() => void handleTriggerResume("followup")}
                  >
                    🚀 Send Follow-up on {receipt.branch}
                  </button>
                </div>
              </div>
            )}

            {/* Uncommitted Worktree Status */}
            {detail.worktree_status && (
              <div className="panel-card">
                <div className="panel-card-header">
                  <h3>Uncommitted Worktree Changes ({receipt.cep})</h3>
                </div>
                <pre className="code-block">{detail.worktree_status}</pre>
              </div>
            )}

            {/* Commits Table */}
            <div className="panel-card">
              <div className="panel-card-header">
                <h3>
                  {activeTurnDetail
                    ? `Turn ${activeTurnDetail.index} Commits`
                    : "Commits"}{" "}
                  ({shortSha(displayedStartSha)}..
                  {shortSha(displayedEndSha ?? receipt.branch)})
                </h3>
              </div>
              {displayedCommits.length === 0 ? (
                <div className="empty-inline">
                  {activeTurnDetail ? (
                    <>
                      No new commits recorded in Turn {activeTurnDetail.index}{" "}
                      on branch <code>{receipt.branch}</code>.
                    </>
                  ) : (
                    <>
                      No new commits recorded on branch{" "}
                      <code>{receipt.branch}</code>.
                    </>
                  )}
                </div>
              ) : (
                <div className="commits-list">
                  {displayedCommits.map((c) => (
                    <div key={c.sha} className="commit-row">
                      <code className="commit-sha">{c.short_sha}</code>
                      <span className="commit-subject">
                        {renderLinkedText(c.subject)}
                      </span>
                      <span className="commit-meta">
                        {c.author} • {c.relative_time}
                      </span>
                    </div>
                  ))}
                </div>
              )}
            </div>

            {/* Diff Stat & Patch */}
            <div className="panel-card">
              <div className="panel-card-header">
                <h3>
                  {activeTurnDetail
                    ? `Turn ${activeTurnDetail.index} Changes Diff`
                    : "Changes Diff"}
                </h3>
                {displayedDiffStat && (
                  <span className="muted-text">
                    Against start commit {shortSha(displayedStartSha)}
                  </span>
                )}
              </div>
              {displayedDiffStat && (
                <pre className="code-block diff-stat-block">
                  {displayedDiffStat}
                </pre>
              )}
              {displayedDiff ? (
                <DiffViewer diff={displayedDiff} />
              ) : (
                <div className="empty-inline">No diff changes to display.</div>
              )}
            </div>
          </div>
        )}

        {activeTab === "logs" && (
          <div className="logs-tab">
            <div className="logs-toolbar">
              <span className="muted-text">
                {displayedLogPath} • <code>{logsCliCommand}</code>
              </span>
              <div className="logs-toolbar-actions">
                <button
                  type="button"
                  className="btn btn-xs btn-secondary"
                  onClick={() => copyText(logsCliCommand, "logs CLI command")}
                >
                  Copy CLI Command
                </button>
                <button
                  type="button"
                  className="btn btn-xs btn-secondary"
                  onClick={onRefreshDetail}
                >
                  ↻ Refresh Logs
                </button>
                <button
                  type="button"
                  className="btn btn-xs btn-secondary"
                  onClick={() => copyText(displayedLog, "run logs")}
                >
                  Copy Logs
                </button>
              </div>
            </div>
            <pre className="code-block logs-block">
              {logSegments.length === 0
                ? "(Log output is empty)"
                : logSegments.map((seg, idx) => {
                    if (seg.kind === "text") {
                      return (
                        <React.Fragment key={`log-text-${idx}`}>
                          {renderLinkedText(seg.text)}
                        </React.Fragment>
                      );
                    }
                    const overrideKey = `${receipt.run_id}:${String(selectedTurn)}:${seg.id}`;
                    const defaultOpen = isRunning && seg.isTrailing;
                    const isOpen =
                      overrideKey in subagentOpenOverrides
                        ? subagentOpenOverrides[overrideKey]
                        : defaultOpen;
                    return (
                      <details
                        key={seg.id}
                        className="log-subagent-block"
                        open={isOpen}
                      >
                        <summary
                          className="log-subagent-summary"
                          aria-expanded={isOpen}
                          onClick={(e) => {
                            e.preventDefault();
                            setSubagentOpenOverrides((prev) => ({
                              ...prev,
                              [overrideKey]: !isOpen,
                            }));
                          }}
                        >
                          <span className="log-subagent-title">
                            {isOpen ? "▾ " : "▸ "}
                            {renderLinkedText(seg.header)}
                          </span>
                          <span className="log-subagent-badge">
                            {seg.stepCount}{" "}
                            {seg.stepCount === 1 ? "step" : "steps"}
                            {isRunning && seg.isTrailing ? " • running" : ""}
                          </span>
                        </summary>
                        <div className="log-subagent-body">
                          {renderLinkedText(seg.body)}
                        </div>
                      </details>
                    );
                  })}
            </pre>
          </div>
        )}

        {activeTab === "prompt" && (
          <div className="prompt-tab">
            {activeTurnDetail ? (
              <div className="panel-card">
                <div className="panel-card-header">
                  <h3>
                    Turn {activeTurnDetail.index} Prompt (
                    {activeTurnDetail.turn.kind} •{" "}
                    {activeTurnDetail.duration_label}
                    {activeTurnProvenance ? ` • ${activeTurnProvenance}` : ""})
                  </h3>
                  <button
                    type="button"
                    className="btn btn-xs btn-secondary"
                    onClick={() =>
                      copyText(
                        activeTurnDetail.prompt,
                        `Turn ${activeTurnDetail.index} prompt`
                      )
                    }
                  >
                    Copy Prompt
                  </button>
                </div>
                <pre className="code-block prompt-block">
                  {renderLinkedText(activeTurnDetail.prompt)}
                </pre>
              </div>
            ) : turns.length > 1 ? (
              turns.map((t) => {
                const turnProvenance = formatTurnProvenance(t.turn);
                return (
                  <div key={t.turn.turn_id} className="panel-card">
                    <div className="panel-card-header">
                      <h3>
                        Turn {t.index} Prompt ({t.turn.kind} • {t.duration_label}
                        {turnProvenance ? ` • ${turnProvenance}` : ""})
                      </h3>
                      <button
                        type="button"
                        className="btn btn-xs btn-secondary"
                        onClick={() =>
                          copyText(t.prompt, `Turn ${t.index} prompt`)
                        }
                      >
                        Copy Prompt
                      </button>
                    </div>
                    <pre className="code-block prompt-block">
                      {renderLinkedText(t.prompt)}
                    </pre>
                  </div>
                );
              })
            ) : (
              <div className="panel-card">
                <div className="panel-card-header">
                  <h3>Task Prompt</h3>
                  <button
                    type="button"
                    className="btn btn-xs btn-secondary"
                    onClick={() => copyText(detail.prompt, "prompt")}
                  >
                    Copy Prompt
                  </button>
                </div>
                <pre className="code-block prompt-block">
                  {renderLinkedText(detail.prompt)}
                </pre>
              </div>
            )}

            <div className="panel-card">
              <div className="panel-card-header">
                <h3>
                  {activeTurnDetail
                    ? `Turn ${activeTurnDetail.index} & Receipt Metadata`
                    : "Receipt Metadata"}
                </h3>
              </div>
              <div className="kv-grid">
                <div>
                  <span className="kv-key">Run ID</span>
                  <code>{receipt.run_id}</code>
                </div>
                {activeTurnDetail && (
                  <div>
                    <span className="kv-key">Turn ID</span>
                    <code>{activeTurnDetail.turn.turn_id}</code>
                  </div>
                )}
                <div>
                  <span className="kv-key">Task ID</span>
                  <code>
                    {activeTurnDetail
                      ? activeTurnDetail.turn.task_id
                      : receipt.task_id}
                  </code>
                </div>
                {activeTurnDetail && (
                  <div>
                    <span className="kv-key">Turn Kind</span>
                    <code>{activeTurnDetail.turn.kind}</code>
                  </div>
                )}
                <div>
                  <span className="kv-key">Title</span>
                  <code>{receipt.title ?? "(prompt fallback)"}</code>
                </div>
                <div>
                  <span className="kv-key">Worktree (Cep)</span>
                  <code>
                    {activeTurnDetail ? activeTurnDetail.turn.cep : receipt.cep}
                  </code>
                </div>
                {metadataTurn?.host_key && (
                  <div>
                    <span className="kv-key">Host</span>
                    <code>{metadataTurn.host_key}</code>
                  </div>
                )}
                {metadataTurn?.repo_key && (
                  <div>
                    <span className="kv-key">Repository</span>
                    <code>{metadataTurn.repo_key}</code>
                  </div>
                )}
                {metadataTurn?.parcelle && (
                  <div>
                    <span className="kv-key">Parcelle</span>
                    <code>{metadataTurn.parcelle}</code>
                  </div>
                )}
                <div>
                  <span className="kv-key">Branch</span>
                  <code>{receipt.branch}</code>
                </div>
                <div>
                  <span className="kv-key">Base Ref</span>
                  <code>{receipt.base ?? "-"}</code>
                </div>
                <div>
                  <span className="kv-key">Start SHA</span>
                  <code>{displayedStartSha}</code>
                </div>
                <div>
                  <span className="kv-key">End SHA</span>
                  <code>{displayedEndSha ?? "-"}</code>
                </div>
                <div>
                  <span className="kv-key">Session ID</span>
                  <code>{receipt.session_id}</code>
                </div>
                <div>
                  <span className="kv-key">Session Path</span>
                  <code>{receipt.session_path}</code>
                </div>
                <div>
                  <span className="kv-key">Tmux Session</span>
                  <code>{receipt.tmux_session || "(inline)"}</code>
                </div>
                <div className="kv-full">
                  <span className="kv-key">Labels</span>
                  <code>
                    {labelEntries.length > 0
                      ? labelEntries.map(([k, v]) => `${k}:${v}`).join(", ")
                      : "(none)"}
                  </code>
                </div>
              </div>
            </div>
          </div>
        )}

        {activeTab === "resume" && !isRunning && (
          <div className="resume-tab">
            {lastResumeResult && (
              <ResumeResultBox
                result={lastResumeResult}
                activeParcelle={activeParcelle}
                busy={busy}
                onCopy={copyText}
                onReleaseWorktree={(cepName) =>
                  void handleReleaseWorktree(cepName, false, false)
                }
              />
            )}

            <div className="panel-card">
              <div className="panel-card-header">
                <h3>1. Trigger Interactive Session Resume</h3>
              </div>
              <p className="muted-text">
                Claims or reuses original worktree <code>{receipt.cep}</code>{" "}
                (or any free pool cep), prepares branch{" "}
                <code>{receipt.branch}</code>, and launches the configured{" "}
                <code>{receipt.profile}</code> resume command (in a{" "}
                {state?.config.tmux_available ? "tmux session" : "process"}{" "}
                attached to session <code>{receipt.session_id}</code>).
              </p>

              {!detail.branch_exists && (
                <div className="branch-recovery-box">
                  <div className="branch-recovery-title">
                    ⚠️ Branch <code>{receipt.branch}</code> no longer exists
                    locally. How would you like to resume in{" "}
                    <code>{receipt.cep}</code>?
                  </div>
                  <div className="branch-recovery-options">
                    <label className="radio-row">
                      <input
                        type="radio"
                        name="branch-recovery"
                        checked={effectiveBranchAction === "recreate"}
                        onChange={() => setBranchAction("recreate")}
                      />
                      <span>
                        Recreate branch <code>{receipt.branch}</code> at{" "}
                        <code>
                          {shortSha(receipt.end_sha ?? receipt.start_sha)}
                        </code>{" "}
                        (<code>--recreate-branch</code>)
                      </span>
                    </label>
                    <label className="radio-row">
                      <input
                        type="radio"
                        name="branch-recovery"
                        checked={effectiveBranchAction === "detach"}
                        onChange={() => setBranchAction("detach")}
                      />
                      <span>
                        Resume on detached HEAD at{" "}
                        <code>
                          {shortSha(receipt.end_sha ?? receipt.start_sha)}
                        </code>{" "}
                        (<code>--detach</code>)
                      </span>
                    </label>
                    <label className="radio-row">
                      <input
                        type="radio"
                        name="branch-recovery"
                        checked={effectiveBranchAction === "new_branch"}
                        onChange={() => setBranchAction("new_branch")}
                      />
                      <span>
                        Create a new branch at{" "}
                        <code>
                          {shortSha(receipt.end_sha ?? receipt.start_sha)}
                        </code>{" "}
                        (<code>-b &lt;new-branch&gt;</code>)
                      </span>
                    </label>
                  </div>
                  {effectiveBranchAction === "new_branch" && (
                    <label className="form-field">
                      <span>New Branch Name</span>
                      <input
                        type="text"
                        className="input"
                        placeholder={`e.g. ${receipt.branch}-v2`}
                        value={newBranchName}
                        onChange={(e) => setNewBranchName(e.target.value)}
                      />
                    </label>
                  )}
                </div>
              )}

              {detail.branch_exists && detail.branch_checked_out_in && (
                <div className="branch-recovery-box">
                  <div className="branch-recovery-title">
                    ⚠️ Branch <code>{receipt.branch}</code> is currently checked
                    out in worktree <code>{detail.branch_checked_out_in}</code>.
                    How would you like to resume in <code>{receipt.cep}</code>?
                  </div>
                  <div className="branch-recovery-options">
                    {detail.branch_holder_can_detach !== false && (
                      <label className="radio-row">
                        <input
                          type="radio"
                          name="branch-recovery"
                          checked={effectiveBranchAction === "detach_holder"}
                          onChange={() => setBranchAction("detach_holder")}
                        />
                        <span>
                          Detach <code>{detail.branch_checked_out_in}</code> and
                          check out <code>{receipt.branch}</code> in{" "}
                          <code>{receipt.cep}</code>
                        </span>
                      </label>
                    )}
                    <label className="radio-row">
                      <input
                        type="radio"
                        name="branch-recovery"
                        checked={effectiveBranchAction === "detach"}
                        onChange={() => setBranchAction("detach")}
                      />
                      <span>
                        Resume on detached HEAD at{" "}
                        <code>{receipt.branch}</code> (<code>--detach</code>)
                      </span>
                    </label>
                    <label className="radio-row">
                      <input
                        type="radio"
                        name="branch-recovery"
                        checked={effectiveBranchAction === "new_branch"}
                        onChange={() => setBranchAction("new_branch")}
                      />
                      <span>
                        Create a new branch from <code>{receipt.branch}</code> (
                        <code>-b &lt;new-branch&gt;</code>)
                      </span>
                    </label>
                  </div>
                  {effectiveBranchAction === "new_branch" && (
                    <label className="form-field">
                      <span>New Branch Name</span>
                      <input
                        type="text"
                        className="input"
                        placeholder={`e.g. ${receipt.branch}-followup`}
                        value={newBranchName}
                        onChange={(e) => setNewBranchName(e.target.value)}
                      />
                    </label>
                  )}
                </div>
              )}

              <div className="resume-controls">
                <label className="form-field">
                  <span>Model Override (optional)</span>
                  <input
                    type="text"
                    className="input"
                    placeholder={
                      receipt.model
                        ? `Current (${receipt.model})`
                        : "Default model"
                    }
                    value={resumeModel}
                    onChange={(e) => setResumeModel(e.target.value)}
                  />
                </label>
                <button
                  type="button"
                  className="btn btn-primary"
                  disabled={busy || !detail.can_resume}
                  onClick={() => void handleTriggerResume("auto")}
                >
                  {busy ? "Resuming…" : "🔄 Trigger Resume Session"}
                </button>
              </div>

              <div className="cli-hint">
                <span className="muted-text">
                  Or run directly in your terminal:
                </span>
                <div className="cli-copy-row">
                  <code>{effectiveCliCommand}</code>
                  <button
                    type="button"
                    className="btn btn-xs btn-secondary"
                    onClick={() =>
                      copyText(effectiveCliCommand, "resume command")
                    }
                  >
                    Copy CLI Command
                  </button>
                </div>
                <span className="muted-text">
                  In <code>tmux</code> mode: detach with{" "}
                  <code>/detach</code> or <code>Ctrl-\</code>, or exit cleanly
                  with <code>/exit</code> (or <code>Ctrl-d</code>) to
                  auto-release <code>{receipt.cep}</code> (or run{" "}
                  <code>cep release {receipt.cep}</code> manually if needed).
                </span>
              </div>
            </div>

            <div className="panel-card">
              <div className="panel-card-header">
                <h3>2. Continue Branch with Autonomous Follow-up Task</h3>
              </div>
              <p className="muted-text">
                Enqueue a follow-up autonomous worker run on the same branch (
                <code>{receipt.branch}</code>) using profile{" "}
                <code>{receipt.profile}</code>
                {labelEntries.length > 0 && (
                  <>
                    {" "}
                    and inheriting labels{" "}
                    <code>
                      {labelEntries.map(([k, v]) => `${k}:${v}`).join(", ")}
                    </code>
                  </>
                )}
                .
              </p>
              <label className="form-field">
                <span>Follow-up Instructions</span>
                <textarea
                  className="textarea"
                  rows={5}
                  placeholder="Address review feedback, add tests, or fix remaining edge cases on this branch…"
                  value={followUpPrompt}
                  onChange={(e) => setFollowUpPrompt(e.target.value)}
                />
              </label>
              <div className="form-footer">
                <button
                  type="button"
                  className="btn btn-primary"
                  disabled={busy || !followUpPrompt.trim()}
                  onClick={() => void handleTriggerResume("followup")}
                >
                  🚀 Enqueue Follow-up on {receipt.branch}
                </button>
              </div>
            </div>
          </div>
        )}
      </div>
    </div>
  );
}

/* ============================================================================
 * Syntax-Highlighted Unified Diff Viewer
 * ========================================================================== */

function DiffViewer({ diff }: { diff: string }): React.ReactElement {
  const lines = useMemo(() => diff.split("\n"), [diff]);
  return (
    <div className="diff-viewer">
      {lines.map((line, i) => {
        let cls = "diff-line";
        if (line.startsWith("+++") || line.startsWith("---")) {
          cls += " diff-file-header";
        } else if (line.startsWith("@@")) {
          cls += " diff-hunk";
        } else if (line.startsWith("+")) {
          cls += " diff-add";
        } else if (line.startsWith("-")) {
          cls += " diff-del";
        } else if (line.startsWith("diff --git")) {
          cls += " diff-git-header";
        }
        return (
          <div key={i} className={cls}>
            {line || " "}
          </div>
        );
      })}
    </div>
  );
}

/* ============================================================================
 * Enqueue Task Modal
 * ========================================================================== */

interface EnqueueModalPrevIds {
  active: Set<string>;
  recent: Set<string>;
  queued: Set<string>;
}

interface EnqueueModalProps {
  state: AppStateResponse;
  existingLabels: Record<string, string[]>;
  initialLabels?: Record<string, string[]>;
  onClose: () => void;
  onCreated: (
    nextState: AppStateResponse | undefined,
    prevIds: EnqueueModalPrevIds
  ) => void;
  notify: (msg: string, tone?: "success" | "error" | "info") => void;
}

function EnqueueModal({
  state,
  existingLabels,
  initialLabels,
  onClose,
  onCreated,
  notify,
}: EnqueueModalProps): React.ReactElement {
  const [title, setTitle] = useState<string>("");
  const [prompt, setPrompt] = useState<string>("");
  const [branch, setBranch] = useState<string>("");
  const [base, setBase] = useState<string>("");
  const [profile, setProfile] = useState<string>(() =>
    state.config.default_profile
      ? ""
      : state.config.profiles[0]?.name ?? ""
  );
  const [model, setModel] = useState<string>("");
  const [labels, setLabels] = useState<Record<string, string[]>>(
    initialLabels ?? {}
  );
  const [pendingLabelInput, setPendingLabelInput] = useState<string>("");
  const [hold, setHold] = useState<boolean>(false);
  const [noTick, setNoTick] = useState<boolean>(false);
  const [submitting, setSubmitting] = useState<boolean>(false);

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape" && !e.defaultPrevented && !submitting) {
        onClose();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [onClose, submitting]);

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!prompt.trim()) {
      notify("Please enter a task prompt", "error");
      return;
    }

    let effectiveLabels = labels;
    if (pendingLabelInput.trim()) {
      const { next, error } = applyLabelSpecsClient(labels, pendingLabelInput);
      if (error) {
        notify(error, "error");
        return;
      }
      effectiveLabels = next;
      setLabels(next);
      setPendingLabelInput("");
    }

    const prevIds: EnqueueModalPrevIds = {
      active: new Set(state.active.map((r) => r.run_id)),
      recent: new Set(state.recent.map((r) => r.run_id)),
      queued: new Set(state.queued.map((t) => t.task_id)),
    };

    setSubmitting(true);
    try {
      const res = await enqueueTask({
        title: title.trim() || undefined,
        prompt,
        branch: branch.trim() || undefined,
        base: base.trim() || undefined,
        profile: profile.trim() || undefined,
        model: model.trim() || undefined,
        labels:
          Object.keys(effectiveLabels).length > 0
            ? effectiveLabels
            : undefined,
        hold: hold || undefined,
        no_tick: noTick,
      });
      notify(res.message, "success");
      onCreated(res.state, prevIds);
    } catch (err) {
      notify(err instanceof Error ? err.message : String(err), "error");
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <div className="modal-backdrop" onClick={onClose}>
      <div
        className="modal-dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby="enqueue-modal-title"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="modal-header">
          <h2 id="enqueue-modal-title">Enqueue New Saisonnier Task</h2>
          <button
            type="button"
            className="btn-close"
            aria-label="Close modal"
            onClick={onClose}
          >
            ×
          </button>
        </div>

        <form onSubmit={handleSubmit} className="modal-form">
          <label className="form-field">
            <span>Title (optional)</span>
            <input
              type="text"
              className="input"
              placeholder="Optional short title (defaults to first line of prompt)…"
              value={title}
              onChange={(e) => setTitle(e.target.value)}
            />
          </label>

          <label className="form-field">
            <span>Task Prompt</span>
            <textarea
              className="textarea"
              rows={7}
              autoFocus
              required
              placeholder="Describe the feature, bugfix, or refactoring for the autonomous coding agent…"
              value={prompt}
              onChange={(e) => setPrompt(e.target.value)}
            />
          </label>

          <div className="form-grid">
            <label className="form-field">
              <span>Target Branch (optional)</span>
              <input
                type="text"
                className="input"
                placeholder={`Auto (${state.config.branch_template})`}
                value={branch}
                onChange={(e) => setBranch(e.target.value)}
              />
            </label>

            <label className="form-field">
              <span>Base Ref (optional)</span>
              <input
                type="text"
                className="input"
                placeholder={`Default (${state.config.base ?? "origin/main"})`}
                value={base}
                onChange={(e) => setBase(e.target.value)}
              />
            </label>

            <label className="form-field">
              <span>Profile</span>
              <select
                className="input"
                value={profile}
                onChange={(e) => setProfile(e.target.value)}
              >
                {state.config.default_profile && (
                  <option value="">
                    Default ({state.config.default_profile})
                  </option>
                )}
                {state.config.profiles.map((p) => (
                  <option key={p.name} value={p.name}>
                    {p.name}
                  </option>
                ))}
              </select>
            </label>

            <label className="form-field">
              <span>Model Override (optional)</span>
              <input
                type="text"
                className="input"
                placeholder={
                  state.config.default_model
                    ? `Default (${state.config.default_model})`
                    : "e.g. sonnet, opus"
                }
                value={model}
                onChange={(e) => setModel(e.target.value)}
              />
            </label>
          </div>

          <div className="form-field">
            <span>Labels (optional, e.g. feature:auth)</span>
            <LabelEditor
              labels={labels}
              onChange={setLabels}
              pendingInput={pendingLabelInput}
              onPendingInputChange={setPendingLabelInput}
              existingLabels={existingLabels}
              disabled={submitting}
              notify={notify}
            />
          </div>

          <label className="checkbox-row">
            <input
              type="checkbox"
              checked={hold}
              onChange={(e) => setHold(e.target.checked)}
            />
            <span>
              Hold in queue (<code>--hold</code>): skip this task when claiming
              free ceps until unheld
            </span>
          </label>

          <label className="checkbox-row">
            <input
              type="checkbox"
              checked={noTick}
              onChange={(e) => setNoTick(e.target.checked)}
            />
            <span>
              Queue only (<code>--no-tick</code>): hold in queue without
              starting immediately on a free cep
            </span>
          </label>

          <div className="modal-footer">
            <button
              type="button"
              className="btn btn-ghost"
              onClick={onClose}
              disabled={submitting}
            >
              Cancel
            </button>
            <button
              type="submit"
              className="btn btn-primary"
              disabled={submitting}
            >
              {submitting
                ? "Enqueuing…"
                : hold
                ? "Enqueue on Hold"
                : noTick
                ? "Add to Queue"
                : "Enqueue & Drain Queue"}
            </button>
          </div>
        </form>
      </div>
    </div>
  );
}
