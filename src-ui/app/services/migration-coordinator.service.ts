import { Injectable } from '@angular/core';
import { TranslocoService } from '@jsverse/transloco';
import { error, info, warn } from '@tauri-apps/plugin-log';
import { message } from '@tauri-apps/plugin-dialog';
import { applyStoreMigration, decideStoreMigration } from 'src-shared-ts/src/store-migration';
import type {
  LiveStoreState,
  StoreCandidate,
  StoreMigrationPorts,
  StoreMigrationSpec,
} from 'src-shared-ts/src/store-migration';
import { STORE_MIGRATIONS } from '../migrations/store-migrations';
import { StoreSnapshotService } from './store-snapshot.service';
import type { LiveStoreRead } from './store-snapshot.service';

const STORE_FALLBACK_LABELS: Record<string, string> = {
  settings: 'settings',
  event_log: 'event log',
};

interface StoreBackup {
  candidate: Omit<StoreCandidate, 'contents'>;
  createdAtMillis: number;
  read: () => Promise<string | null>;
}

/** Migrates stores before services read them, restoring compatible candidates when needed. */
@Injectable({
  providedIn: 'root',
})
export class MigrationCoordinatorService {
  constructor(
    private storeSnapshotService: StoreSnapshotService,
    private translate: TranslocoService
  ) {}

  public async run(): Promise<void> {
    for (const spec of STORE_MIGRATIONS) {
      await this.runStore(spec);
    }
  }

  private async runStore(spec: StoreMigrationSpec): Promise<void> {
    const live = await this.storeSnapshotService.readLiveStore(spec.storeName);
    const decision = await decideStoreMigration(this.candidates(spec.storeName, live), spec);
    for (const report of decision.reports) {
      if (report.viable) {
        info(
          `[MigrationCoordinator] ${spec.storeName}: candidate '${report.id}' is ${
            report.atTarget ? 'at the current schema' : 'viable after migration'
          }`
        );
      } else {
        warn(
          `[MigrationCoordinator] ${spec.storeName}: skipping candidate '${report.id}' (${report.reason})`
        );
      }
    }
    switch (decision.action) {
      case 'keep-live':
        info(`[MigrationCoordinator] ${spec.storeName}: live store is current, nothing to do`);
        break;
      case 'defer':
        warn(
          `[MigrationCoordinator] ${spec.storeName}: live store could not be read and no backup was viable, leaving it untouched`
        );
        break;
      case 'install':
        info(
          `[MigrationCoordinator] ${spec.storeName}: installing candidate '${decision.selectedId}' (checkpoint reason '${decision.checkpointReason}')`
        );
        break;
      case 'install-defaults':
        if (decision.hadCandidates) {
          error(
            `[MigrationCoordinator] ${spec.storeName}: no viable candidate, quarantining the live store and recovering each key where possible`
          );
        } else {
          info(`[MigrationCoordinator] ${spec.storeName}: no store yet, installing defaults`);
        }
        break;
    }
    await applyStoreMigration(decision, this.liveState(live), spec, this.createPorts());
    // without a viable store, the old checkpoints may be the only good data left
    if (decision.action === 'keep-live' || decision.action === 'install')
      await this.pruneCheckpoints(spec.storeName);
  }

  private async pruneCheckpoints(storeName: string): Promise<void> {
    try {
      const pruned = await this.storeSnapshotService.pruneCheckpoints(storeName);
      if (pruned > 0)
        info(`[MigrationCoordinator] ${storeName}: pruned ${pruned} superseded checkpoints`);
    } catch (e) {
      warn(`[MigrationCoordinator] ${storeName}: checkpoints could not be pruned (${e})`);
    }
  }

  /** Yields the live store, then the backups newest first, each read only when it is requested. */
  private async *candidates(
    storeName: string,
    live: LiveStoreRead
  ): AsyncGenerator<StoreCandidate> {
    if (live.exists) yield { id: 'live', kind: 'live', contents: live.contents };
    for (const { candidate, read } of await this.listBackups(storeName)) {
      let contents: string | null = null;
      try {
        contents = await read();
      } catch (e) {
        warn(`[MigrationCoordinator] ${storeName}: skipping backup '${candidate.id}' (${e})`);
      }
      yield { ...candidate, contents };
    }
  }

  private async listBackups(storeName: string): Promise<StoreBackup[]> {
    const backups: StoreBackup[] = [];

    // the rolling snapshot
    try {
      const snapshot = await this.storeSnapshotService.readSnapshot(storeName);
      if (snapshot !== null)
        backups.push({
          candidate: { id: 'snapshot', kind: 'snapshot' },
          createdAtMillis: snapshot.modifiedAtMillis,
          read: async () => snapshot.contents,
        });
    } catch (e) {
      warn(`[MigrationCoordinator] ${storeName}: rolling snapshot could not be read (${e})`);
      backups.push({
        candidate: { id: 'snapshot', kind: 'snapshot' },
        createdAtMillis: 0,
        read: async () => null,
      });
    }

    // the checkpoints
    try {
      for (const checkpoint of await this.storeSnapshotService.listCheckpoints(storeName)) {
        backups.push({
          candidate: { id: checkpoint.id, kind: 'checkpoint' },
          createdAtMillis: checkpoint.createdAtMillis,
          read: async () =>
            checkpoint.contentFileExists
              ? this.storeSnapshotService.readCheckpoint(storeName, checkpoint.id)
              : null,
        });
      }
    } catch (e) {
      warn(`[MigrationCoordinator] ${storeName}: checkpoints could not be listed (${e})`);
      backups.push({
        candidate: { id: 'checkpoints', kind: 'checkpoint' },
        createdAtMillis: 0,
        read: async () => null,
      });
    }

    // newest first, a checkpoint before a snapshot of the same age
    return backups.sort(
      (a, b) =>
        b.createdAtMillis - a.createdAtMillis ||
        Number(b.candidate.kind === 'checkpoint') - Number(a.candidate.kind === 'checkpoint')
    );
  }

  private liveState(live: LiveStoreRead): LiveStoreState {
    if (live.contents === null)
      return { exists: live.exists, parsesAsObject: false, contents: null, parsed: null };
    try {
      const parsed: unknown = JSON.parse(live.contents);
      if (typeof parsed !== 'object' || parsed === null || Array.isArray(parsed))
        throw new Error('not a JSON object');
      return {
        exists: true,
        parsesAsObject: true,
        contents: live.contents,
        parsed: parsed as Record<string, unknown>,
      };
    } catch {
      return { exists: true, parsesAsObject: false, contents: live.contents, parsed: null };
    }
  }

  private createPorts(): StoreMigrationPorts {
    return {
      createCheckpoint: (storeName, reason, schemaVersions, contents) =>
        this.storeSnapshotService
          .createCheckpoint(storeName, reason, schemaVersions, contents)
          .then(() => undefined),
      quarantineStore: async (storeName) => {
        const quarantined = await this.storeSnapshotService.quarantineStore(storeName);
        info(
          `[MigrationCoordinator] ${storeName}: ${
            quarantined ? 'live store quarantined' : 'no live store to quarantine'
          }`
        );
      },
      replaceStore: (storeName, contents) =>
        this.storeSnapshotService.replaceStore(storeName, contents),
      notifyFallback: async (storeName) => {
        const label = STORE_FALLBACK_LABELS[storeName] ?? storeName;
        void message(this.translate.translate('migration-recovery.message', { store: label }), {
          title: this.translate.translate('migration-recovery.title', { store: label }),
          kind: 'error',
        }).catch((e) => {
          warn(`[MigrationCoordinator] ${storeName}: failed to show the recovery dialog: ${e}`);
        });
      },
    };
  }
}
