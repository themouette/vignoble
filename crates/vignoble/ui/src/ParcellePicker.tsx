import React, { useMemo, useState } from "react";
import type { ParcelleEntry } from "./types";

export type ParcelleGroupMode = "repo" | "host";

export interface ParcelleGroup {
  key: string;
  label: string;
  isCurrentGroup: boolean;
  isDirnameFallback: boolean;
  entries: ParcelleEntry[];
}

// Anchor repository ordering on `is_current` so selecting another parcelle does not reorder groups.
export function groupParcelles(
  entries: readonly ParcelleEntry[],
  mode: ParcelleGroupMode,
  currentId?: string | null
): ParcelleGroup[] {
  if (entries.length === 0) {
    return [];
  }

  const anchorEntry =
    entries.find((e) => e.is_current) ??
    (currentId != null ? entries.find((e) => e.id === currentId) : undefined) ??
    null;

  const byKey = new Map<string, ParcelleGroup>();

  for (const entry of entries) {
    const rawKey = mode === "repo" ? entry.repo_key : entry.host_key;
    const groupKey =
      rawKey.trim() ||
      (mode === "repo" ? entry.name : entry.host?.trim() || "local");

    let group = byKey.get(groupKey);
    if (!group) {
      group = {
        key: groupKey,
        label: groupKey,
        isCurrentGroup: false,
        isDirnameFallback: false,
        entries: [],
      };
      byKey.set(groupKey, group);
    }

    group.entries.push(entry);

    if (
      entry.is_current ||
      (anchorEntry !== null &&
        (mode === "repo"
          ? anchorEntry.repo_key === groupKey
          : anchorEntry.host_key === groupKey))
    ) {
      group.isCurrentGroup = true;
    }

    if (mode === "repo" && entry.repo_key_is_dirname_fallback) {
      group.isDirnameFallback = true;
    }
  }

  const groups = Array.from(byKey.values());

  for (const group of groups) {
    group.entries.sort((a, b) => {
      if (a.is_current !== b.is_current) {
        return a.is_current ? -1 : 1;
      }
      return 0;
    });
  }

  if (mode === "repo") {
    groups.sort((a, b) => {
      if (a.isCurrentGroup !== b.isCurrentGroup) {
        return a.isCurrentGroup ? -1 : 1;
      }
      return 0;
    });
  }

  return groups;
}

function formatParcelleOptionLabel(
  entry: ParcelleEntry,
  mode: ParcelleGroupMode
): string {
  const prefix = entry.is_current ? "📍 " : entry.is_remote ? "🌐 " : "🌿 ";
  if (mode === "repo") {
    const hostLabel =
      entry.host && entry.host_key && entry.host_key !== entry.host
        ? `${entry.host_key} · ${entry.host}`
        : entry.host || entry.host_key;
    const hostSuffix = hostLabel ? ` (${hostLabel})` : "";
    const fallbackSuffix = entry.repo_key_is_dirname_fallback
      ? " (derived from directory name)"
      : "";
    return `${prefix}${entry.name}${hostSuffix}${fallbackSuffix}`;
  }

  const hostDetail =
    entry.host && entry.host !== entry.host_key ? ` (${entry.host})` : "";
  const repoDetail = entry.repo_key_is_dirname_fallback
    ? `${entry.repo_key} (derived from directory name)`
    : entry.repo_key;
  return `${prefix}${entry.name}${hostDetail} — ${repoDetail}`;
}

export interface ParcellePickerProps {
  parcelles: ParcelleEntry[];
  selectedParcelleId: string | null;
  onSelectParcelle: (nextId: string) => void;
}

export function ParcellePicker({
  parcelles,
  selectedParcelleId,
  onSelectParcelle,
}: ParcellePickerProps): React.ReactElement {
  const [mode, setMode] = useState<ParcelleGroupMode>("repo");

  const currentParcelleId = useMemo(
    () => parcelles.find((p) => p.is_current)?.id ?? null,
    [parcelles]
  );

  const groups = useMemo(
    () => groupParcelles(parcelles, mode, currentParcelleId),
    [parcelles, mode, currentParcelleId]
  );

  const activeParcelle = useMemo(
    () => parcelles.find((p) => p.id === selectedParcelleId) ?? null,
    [parcelles, selectedParcelleId]
  );

  return (
    <div className="parcelle-picker">
      <select
        className="parcelle-select"
        aria-label="Select parcelle"
        value={selectedParcelleId ?? ""}
        onChange={(e) => onSelectParcelle(e.target.value)}
      >
        {groups.map((group) => {
          const groupLabel =
            mode === "repo"
              ? `${group.isCurrentGroup ? "📍 " : ""}${group.label}${
                  group.isDirnameFallback
                    ? " (derived from directory name)"
                    : ""
                }`
              : `${group.isCurrentGroup ? "📍 " : ""}${group.label}`;
          return (
            <optgroup key={`${mode}:${group.key}`} label={groupLabel}>
              {group.entries.map((entry) => (
                <option key={entry.id} value={entry.id}>
                  {formatParcelleOptionLabel(entry, mode)}
                </option>
              ))}
            </optgroup>
          );
        })}
      </select>

      <div
        className="parcelle-pivot-toggle"
        role="group"
        aria-label="Group parcelles by"
      >
        <button
          type="button"
          className={`parcelle-pivot-btn ${
            mode === "repo" ? "parcelle-pivot-btn-active" : ""
          }`}
          aria-pressed={mode === "repo"}
          title="Group parcelles by repository (current repository first)"
          onClick={() => setMode("repo")}
        >
          By repo
        </button>
        <button
          type="button"
          className={`parcelle-pivot-btn ${
            mode === "host" ? "parcelle-pivot-btn-active" : ""
          }`}
          aria-pressed={mode === "host"}
          title="Group parcelles by host"
          onClick={() => setMode("host")}
        >
          By host
        </button>
      </div>

      {activeParcelle?.repo_key_is_dirname_fallback && (
        <span
          className="parcelle-fallback-hint"
          title={`Repository key '${activeParcelle.repo_key}' is derived from directory name`}
        >
          derived from directory name
        </span>
      )}
    </div>
  );
}
