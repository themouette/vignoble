import React, { useMemo } from "react";
import type {
  HostReachability,
  HostSummary,
  HostUpdateState,
  ParcelleEntry,
  ParcelleHostObservation,
} from "./types";

export type {
  HostReachability,
  HostSummary,
  HostUpdateState,
  ParcelleHostObservation,
};

interface HostBucket {
  hostKey: string;
  hosts: string[];
  isLocal: boolean;
  parcelleIds: string[];
  staticVersion: string | null;
  staticVersionDrift: string | null;
  hasObservation: boolean;
  latestObsSeq: number;
  observedReachability: "reachable" | "unreachable";
  observedError: string | null;
  latestVersionSeq: number;
  observedVersion: string | null;
  latestDriftSeq: number;
  hasReachableDriftObservation: boolean;
  observedVersionDrift: string | null;
}

// Group parcelles by host_key in first-seen order and merge observed state per host.
export function summarizeHosts(
  parcelles: readonly ParcelleEntry[],
  observations: Readonly<
    Record<string, ParcelleHostObservation | undefined>
  > = {}
): HostSummary[] {
  if (parcelles.length === 0) {
    return [];
  }

  const byHostKey = new Map<string, HostBucket>();

  for (const entry of parcelles) {
    const hostKey = entry.host_key.trim() || entry.host?.trim() || "local";
    const literalHost = entry.host?.trim() ?? "";

    let bucket = byHostKey.get(hostKey);
    if (!bucket) {
      bucket = {
        hostKey,
        hosts: [],
        isLocal: hostKey === "local" && !entry.is_remote && literalHost === "",
        parcelleIds: [],
        staticVersion: null,
        staticVersionDrift: null,
        hasObservation: false,
        latestObsSeq: -1,
        observedReachability: "reachable",
        observedError: null,
        latestVersionSeq: -1,
        observedVersion: null,
        latestDriftSeq: -1,
        hasReachableDriftObservation: false,
        observedVersionDrift: null,
      };
      byHostKey.set(hostKey, bucket);
    }

    if (entry.is_remote || literalHost !== "") {
      bucket.isLocal = false;
    }

    if (literalHost && !bucket.hosts.includes(literalHost)) {
      bucket.hosts.push(literalHost);
    }

    if (!bucket.parcelleIds.includes(entry.id)) {
      bucket.parcelleIds.push(entry.id);
    }

    const staticVersion = entry.version?.trim() || null;
    if (staticVersion && bucket.staticVersion === null) {
      bucket.staticVersion = staticVersion;
    }

    const staticDrift = entry.version_drift?.trim() || null;
    if (staticDrift && bucket.staticVersionDrift === null) {
      bucket.staticVersionDrift = staticDrift;
    }

    const obs = observations[entry.id];
    if (obs) {
      const obsSeq = obs.seq ?? 0;

      if (!bucket.hasObservation || obsSeq >= bucket.latestObsSeq) {
        bucket.hasObservation = true;
        bucket.latestObsSeq = obsSeq;
        bucket.observedReachability = obs.reachability;
        bucket.observedError =
          obs.reachability === "unreachable"
            ? obs.error?.trim() || "Unreachable"
            : null;
      }

      const obsVersion = obs.version?.trim() || null;
      if (obsVersion && obsSeq >= bucket.latestVersionSeq) {
        bucket.latestVersionSeq = obsSeq;
        bucket.observedVersion = obsVersion;
      }

      if (obs.reachability === "reachable" && obsSeq >= bucket.latestDriftSeq) {
        bucket.latestDriftSeq = obsSeq;
        bucket.hasReachableDriftObservation = true;
        bucket.observedVersionDrift = obs.versionDrift?.trim() || null;
      } else if (
        obs.versionDrift?.trim() &&
        !bucket.hasReachableDriftObservation &&
        bucket.observedVersionDrift === null
      ) {
        bucket.observedVersionDrift = obs.versionDrift.trim();
      }
    }
  }

  return Array.from(byHostKey.values()).map((bucket) => {
    const version = bucket.observedVersion ?? bucket.staticVersion ?? null;
    const versionDrift = bucket.hasReachableDriftObservation
      ? bucket.observedVersionDrift
      : bucket.observedVersionDrift ?? bucket.staticVersionDrift ?? null;
    const reachability: HostReachability = bucket.hasObservation
      ? bucket.observedReachability
      : bucket.isLocal || bucket.staticVersion !== null
      ? "reachable"
      : "unknown";
    const error = reachability === "unreachable" ? bucket.observedError : null;

    return {
      hostKey: bucket.hostKey,
      hosts: bucket.hosts,
      isLocal: bucket.isLocal,
      parcelleIds: bucket.parcelleIds,
      version,
      versionDrift,
      reachability,
      error,
    };
  });
}

export interface HostPanelProps {
  parcelles: readonly ParcelleEntry[];
  observations?: Readonly<Record<string, ParcelleHostObservation | undefined>>;
  activeHostKey?: string | null;
  hostUpdates?: Readonly<Record<string, HostUpdateState | undefined>>;
  onUpdateHost?: (host: HostSummary) => void;
}

export function HostPanel({
  parcelles,
  observations,
  activeHostKey,
  hostUpdates,
  onUpdateHost,
}: HostPanelProps): React.ReactElement | null {
  const hosts = useMemo(
    () => summarizeHosts(parcelles, observations),
    [parcelles, observations]
  );

  if (hosts.length === 0) {
    return null;
  }

  return (
    <section className="host-panel" aria-label="Hosts">
      <div className="host-panel-header">
        <h3 className="host-panel-title">Hosts</h3>
        <span className="count-pill">{hosts.length}</span>
      </div>
      <div className="host-panel-list">
        {hosts.map((host) => {
          const distinctHosts = host.hosts.filter((h) => h !== host.hostKey);
          const isActiveHost =
            activeHostKey != null && activeHostKey === host.hostKey;
          const reachabilityTone =
            host.reachability === "reachable"
              ? "green"
              : host.reachability === "unreachable"
              ? "red"
              : "grey";
          const reachabilityLabel =
            host.reachability === "reachable"
              ? "reachable"
              : host.reachability === "unreachable"
              ? "unreachable"
              : "not loaded";
          const formattedVersion = host.version
            ? `v${host.version.replace(/^v/, "")}`
            : null;
          const updateState = hostUpdates?.[host.hostKey];
          const isUpdating = Boolean(updateState?.updating);
          const updateFeedback = updateState?.message?.trim() || null;

          return (
            <div
              key={host.hostKey}
              className={`host-panel-row ${
                isActiveHost ? "host-panel-row-active" : ""
              }`}
            >
              <div className="host-panel-row-main">
                <span className="host-panel-name">
                  <span aria-hidden="true">{host.isLocal ? "💻" : "🌐"}</span>{" "}
                  <strong>{host.hostKey}</strong>
                </span>
                {distinctHosts.length > 0 && (
                  <span
                    className="host-panel-targets"
                    title={host.hosts.join(", ")}
                  >
                    ({distinctHosts.join(", ")})
                  </span>
                )}
                {formattedVersion && (
                  <code className="host-version">{formattedVersion}</code>
                )}
                <span
                  className={`badge badge-${reachabilityTone} host-reachability-badge`}
                  title={
                    host.reachability === "unreachable" && host.error
                      ? host.error
                      : host.reachability === "unknown"
                      ? "Select a parcelle on this host to load its state"
                      : undefined
                  }
                >
                  {reachabilityLabel}
                </span>
                {host.versionDrift && (
                  <span
                    className="badge badge-yellow host-drift-badge"
                    title={
                      host.isLocal
                        ? "Run 'vignoble update'"
                        : `Run 'vignoble update --host ${host.hostKey}'`
                    }
                  >
                    ⚠️ {host.versionDrift}
                  </span>
                )}
                {!host.isLocal && (
                  <button
                    type="button"
                    className="btn btn-xs btn-secondary host-update-btn"
                    disabled={isUpdating || !onUpdateHost}
                    aria-label={`Update host ${host.hostKey}`}
                    title={`Run 'vignoble update --yes' on ${host.hostKey}`}
                    onClick={() => onUpdateHost?.(host)}
                  >
                    {isUpdating ? "Updating…" : "↻ Update"}
                  </button>
                )}
              </div>
              {host.reachability === "unreachable" &&
                host.error &&
                host.error !== updateFeedback && (
                  <div className="host-panel-error" title={host.error}>
                    {host.error}
                  </div>
                )}
              {updateFeedback && (
                <div
                  className={
                    updateState?.result === "error"
                      ? "host-panel-error host-update-feedback"
                      : "host-panel-result host-update-feedback"
                  }
                  title={updateFeedback}
                >
                  {updateState?.result === "error"
                    ? updateFeedback
                    : `✔ ${updateFeedback}`}
                </div>
              )}
            </div>
          );
        })}
      </div>
    </section>
  );
}
