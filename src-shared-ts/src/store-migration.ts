import { isEqual } from 'lodash';
import { runMigrations } from './migration-runner';
import type { MigrationDefinition, MigrationResult, Versioned } from './migration-runner';

export interface StoreMigrationSpec {
  storeName: string;
  migrations: Record<string, MigrationDefinition<Versioned>>;
  defaults: Record<string, unknown>;
}

export type StoreCandidateKind = 'live' | 'snapshot' | 'checkpoint';

export interface StoreCandidate {
  id: string;
  kind: StoreCandidateKind;
  /** Raw store bytes; null marks a candidate that exists but cannot be read. */
  contents: string | null;
}

export interface CandidateReport {
  id: string;
  kind: StoreCandidateKind;
  viable: boolean;
  atTarget: boolean;
  reason?: string;
}

/** 'store-rollback' saves data that another release may load, 'invalid-store' data that failed to migrate. */
export type StoreCheckpointReason =
  'schema-migration' | 'normalization' | 'store-rollback' | 'invalid-store';

export type StoreMigrationDecision =
  | { action: 'keep-live'; reports: CandidateReport[] }
  | { action: 'defer'; reports: CandidateReport[] }
  | {
      action: 'install';
      contents: string;
      selectedId: string;
      checkpointLive: boolean;
      quarantineLive: boolean;
      checkpointReason: StoreCheckpointReason;
      reports: CandidateReport[];
    }
  | {
      action: 'install-defaults';
      contents: string;
      checkpointReason: StoreCheckpointReason;
      hadCandidates: boolean;
      reports: CandidateReport[];
    };

export interface StoreMigrationPorts {
  createCheckpoint(
    storeName: string,
    reason: string,
    schemaVersions: Record<string, number>,
    contents: string
  ): Promise<void>;
  /** Must move the live file aside or resolve for an absent file; a rejection blocks the caller. */
  quarantineStore(storeName: string): Promise<void>;
  replaceStore(storeName: string, contents: string): Promise<void>;
  notifyFallback(storeName: string): Promise<void>;
}

export interface LiveStoreState {
  exists: boolean;
  parsesAsObject: boolean;
  contents: string | null;
  parsed: Record<string, unknown> | null;
}

interface CandidateEvaluation {
  report: CandidateReport;
  readable: boolean;
  /** Whether a key failed to migrate, as opposed to being from a newer or a too old release. */
  invalid: boolean;
  parsed: Record<string, unknown> | null;
  migrated: Record<string, unknown> | null;
  resolved: Record<string, unknown>;
  migratedAnyKey: boolean;
}

/** Takes candidates in order of preference and requests no more of them after the first viable one. */
export async function decideStoreMigration(
  candidates: Iterable<StoreCandidate> | AsyncIterable<StoreCandidate>,
  spec: StoreMigrationSpec
): Promise<StoreMigrationDecision> {
  const evaluations: CandidateEvaluation[] = [];
  let selected: CandidateEvaluation | undefined;
  for await (const candidate of candidates) {
    const evaluation = await evaluateCandidate(candidate, spec);
    evaluations.push(evaluation);
    if (evaluation.report.viable) {
      selected = evaluation;
      break;
    }
  }
  const reports = evaluations.map((evaluation) => evaluation.report);
  const live = evaluations.find((e) => e.report.kind === 'live');
  // pruning keeps each reason apart, so invalid data never displaces data that can be restored
  const recoveryReason = live?.invalid ? 'invalid-store' : 'store-rollback';
  if (!selected) {
    if (live && !live.readable) return { action: 'defer', reports };
    return {
      action: 'install-defaults',
      contents: recoveredContents(evaluations, spec),
      checkpointReason: recoveryReason,
      hadCandidates: evaluations.length > 0,
      reports,
    };
  }
  if (selected.report.kind === 'live') {
    const contents = JSON.stringify(selected.migrated);
    // key order varies between saves, and only the serialized form drops undefined values
    if (isEqual(selected.parsed, JSON.parse(contents))) return { action: 'keep-live', reports };
    return {
      action: 'install',
      contents,
      selectedId: selected.report.id,
      checkpointLive: true,
      quarantineLive: false,
      checkpointReason: selected.migratedAnyKey ? 'schema-migration' : 'normalization',
      reports,
    };
  }
  return {
    action: 'install',
    contents: JSON.stringify(selected.migrated),
    selectedId: selected.report.id,
    checkpointLive: live?.parsed != null,
    quarantineLive: live !== undefined && live.parsed === null,
    checkpointReason: recoveryReason,
    reports,
  };
}

export async function applyStoreMigration(
  decision: StoreMigrationDecision,
  live: LiveStoreState,
  spec: StoreMigrationSpec,
  ports: StoreMigrationPorts
): Promise<void> {
  if (decision.action === 'keep-live' || decision.action === 'defer') return;
  if (decision.action === 'install') {
    if (decision.checkpointLive && live.contents !== null) {
      await ports.createCheckpoint(
        spec.storeName,
        decision.checkpointReason,
        schemaVersionVector(live.parsed),
        live.contents
      );
    }
    if (decision.quarantineLive) await ports.quarantineStore(spec.storeName);
    await ports.replaceStore(spec.storeName, decision.contents);
    return;
  }
  if (live.parsed !== null && live.contents !== null) {
    await ports.createCheckpoint(
      spec.storeName,
      decision.checkpointReason,
      schemaVersionVector(live.parsed),
      live.contents
    );
  }
  await ports.quarantineStore(spec.storeName);
  await ports.replaceStore(spec.storeName, decision.contents);
  if (decision.hadCandidates) await ports.notifyFallback(spec.storeName);
}

/** The core rejects a checkpoint with a version outside u32, and that stops startup. */
const MAX_RECORDED_VERSION = 0xffffffff;

/** The version of every versioned key in a store, including keys that this release does not know. */
export function schemaVersionVector(
  parsed: Record<string, unknown> | null
): Record<string, number> {
  const versions: Record<string, number> = {};
  if (!parsed) return versions;
  for (const [key, value] of Object.entries(parsed)) {
    if (typeof value !== 'object' || value === null) continue;
    const { version } = value as Versioned;
    if (Number.isInteger(version) && version >= 0 && version <= MAX_RECORDED_VERSION)
      versions[key] = version;
  }
  return versions;
}

async function evaluateCandidate(
  candidate: StoreCandidate,
  spec: StoreMigrationSpec
): Promise<CandidateEvaluation> {
  const report: CandidateReport = {
    id: candidate.id,
    kind: candidate.kind,
    viable: false,
    atTarget: false,
  };
  const unviable = (
    reason: string,
    parsed: Record<string, unknown> | null
  ): CandidateEvaluation => ({
    report: { ...report, reason },
    readable: candidate.contents !== null,
    invalid: true,
    parsed,
    migrated: null,
    resolved: {},
    migratedAnyKey: false,
  });
  if (candidate.contents === null) return unviable('candidate could not be read', null);
  let parsed: Record<string, unknown>;
  try {
    const value: unknown = JSON.parse(candidate.contents);
    if (typeof value !== 'object' || value === null || Array.isArray(value))
      throw new Error('not a JSON object');
    parsed = value as Record<string, unknown>;
  } catch {
    return unviable('candidate is not a JSON object', null);
  }
  const migrated = structuredClone(parsed);
  const resolved: Record<string, unknown> = {};
  const failures: string[] = [];
  let invalid = false;
  let migratedAnyKey = false;
  for (const [key, definition] of Object.entries(spec.migrations)) {
    if (!(key in migrated)) {
      migrated[key] = definition.createFromStore?.(parsed) ?? structuredClone(spec.defaults[key]);
      resolved[key] = structuredClone(migrated[key]);
      continue;
    }
    const result = await runMigrations(migrated[key] as Versioned, definition, parsed);
    if (result.status !== 'migrated' && result.status !== 'unchanged') {
      failures.push(describeFailure(key, result, definition.targetVersion));
      if (result.status === 'failed') invalid = true;
      continue;
    }
    if (result.value.version !== definition.targetVersion) {
      failures.push(
        `key '${key}' finished at version ${result.value.version} instead of ${definition.targetVersion}`
      );
      invalid = true;
      continue;
    }
    migrated[key] = result.value;
    resolved[key] = result.value;
    if (result.status === 'migrated') migratedAnyKey = true;
  }
  if (failures.length > 0) {
    return {
      report: { ...report, reason: failures.join('; ') },
      readable: true,
      invalid,
      parsed,
      migrated: null,
      resolved,
      migratedAnyKey,
    };
  }
  return {
    report: { ...report, viable: true, atTarget: !migratedAnyKey },
    readable: true,
    invalid: false,
    parsed,
    migrated,
    resolved,
    migratedAnyKey,
  };
}

function describeFailure(
  key: string,
  result: MigrationResult<Versioned>,
  targetVersion: number
): string {
  switch (result.status) {
    case 'future':
      return `key '${key}' is at version ${result.value.version}, which is from a newer release (this release supports ${targetVersion})`;
    case 'unsupported':
      return `key '${key}' is at version ${result.value.version}, which is below the minimum supported version ${result.minimumSupportedVersion}`;
    case 'failed':
      return `migrating key '${key}' to version ${result.targetVersion} failed: ${result.cause}`;
    default:
      return `key '${key}' unexpectedly reported ${result.status}`;
  }
}

function recoveredContents(evaluations: CandidateEvaluation[], spec: StoreMigrationSpec): string {
  const contents: Record<string, unknown> = {};
  const liveParsed = evaluations.find((evaluation) => evaluation.report.kind === 'live')?.parsed;
  if (liveParsed) {
    for (const [key, value] of Object.entries(liveParsed)) {
      if (!(key in spec.migrations)) contents[key] = value;
    }
  }
  for (const [key, value] of Object.entries(spec.defaults)) {
    const recovered = evaluations.find((evaluation) => key in evaluation.resolved)?.resolved[key];
    contents[key] = structuredClone(recovered ?? value);
  }
  return JSON.stringify(contents);
}
