import type {
  HostReachability,
  HostSummary,
  ParcelleEntry,
  ParcelleHostObservation,
} from "./types";

export type { HostReachability, HostSummary, ParcelleHostObservation };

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
