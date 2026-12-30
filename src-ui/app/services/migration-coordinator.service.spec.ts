import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { TranslocoService } from '@jsverse/transloco';
import { EVENT_LOG_STORE_MIGRATION, STORE_MIGRATIONS } from '../migrations/store-migrations';
import { MigrationCoordinatorService } from './migration-coordinator.service';
import { StoreSnapshotService } from './store-snapshot.service';

const mocks = vi.hoisted(() => {
  const files: Record<string, string> = {};
  const calls: string[] = [];
  const ok = <T>(data: T) => ({ status: 'ok' as const, data });
  const commands = {
    storeSafetyReadSnapshot: vi.fn(async () => ok(null)),
    storeSafetyListCheckpoints: vi.fn(),
    storeSafetyReadCheckpoint: vi.fn(),
    storeSafetyCreateCheckpoint: vi.fn(async (store: string) => ok(calls.push(`save ${store}`))),
    storeSafetyQuarantineStore: vi.fn(async () => ok(null)),
    storeSafetyReplaceStore: vi.fn(async (file: string, contents: string) => {
      files[file] = contents;
      return ok(calls.push(`replace ${file}`));
    }),
    storeSafetyPruneCheckpoints: vi.fn(),
  };
  return { files, calls, commands, ok };
});

vi.mock('src-ui/app/bindings', () => ({ commands: mocks.commands }));
vi.mock('@tauri-apps/plugin-log', () => ({
  debug: vi.fn(),
  info: vi.fn(),
  warn: vi.fn(),
  error: vi.fn(),
}));
vi.mock('@tauri-apps/plugin-dialog', () => ({ message: vi.fn(async () => undefined) }));
vi.mock('@tauri-apps/api/app', () => ({ getVersion: vi.fn(async () => '1.0.0') }));
vi.mock('@tauri-apps/api/path', () => ({
  appDataDir: vi.fn(async () => 'data'),
  join: vi.fn(async (_dir: string, file: string) => file),
}));
vi.mock('@tauri-apps/plugin-fs', () => ({
  exists: vi.fn(async (file: string) => file in mocks.files),
  readTextFile: vi.fn(async (file: string) => mocks.files[file]),
}));
vi.mock('@tauri-apps/plugin-store', () => ({
  LazyStore: class {
    reload = vi.fn(async () => undefined);
  },
}));

const EVENT_LOG_VERSION = EVENT_LOG_STORE_MIGRATION.migrations['EVENT_LOG'].targetVersion;
const eventLog = (version: number, logs: unknown[] = []) =>
  JSON.stringify({ EVENT_LOG: { logs, version } });

describe('MigrationCoordinatorService', () => {
  const run = () =>
    new MigrationCoordinatorService(new StoreSnapshotService(), {
      translate: (key: string) => key,
    } as unknown as TranslocoService).run();

  beforeEach(() => {
    vi.clearAllMocks();
    mocks.calls.length = 0;
    for (const spec of STORE_MIGRATIONS)
      mocks.files[`${spec.storeName}.dat`] = JSON.stringify(spec.defaults);
    mocks.commands.storeSafetyListCheckpoints.mockResolvedValue(mocks.ok([]));
    mocks.commands.storeSafetyPruneCheckpoints.mockImplementation(async (store: string) => {
      mocks.calls.push(`prune ${store}`);
      return mocks.ok(0);
    });
  });

  it('starts on a current live store without reading a backup or writing the store', async () => {
    await run();

    expect(mocks.commands.storeSafetyReadSnapshot).not.toHaveBeenCalled();
    expect(mocks.commands.storeSafetyReadCheckpoint).not.toHaveBeenCalled();
    expect(mocks.calls).toEqual(['prune settings', 'prune event_log']);
  });

  it('restores the newest compatible checkpoint and prunes only once it is installed', async () => {
    mocks.files['event_log.dat'] = eventLog(EVENT_LOG_VERSION + 1);
    const contents: Record<string, string> = {
      newer: eventLog(EVENT_LOG_VERSION + 1),
      compatible: eventLog(EVENT_LOG_VERSION, ['compatible']),
      older: eventLog(EVENT_LOG_VERSION, ['older']),
    };
    mocks.commands.storeSafetyListCheckpoints.mockResolvedValue(
      mocks.ok([
        { id: 'older', createdAtMillis: 1, contentFileExists: true },
        { id: 'newer', createdAtMillis: 3, contentFileExists: true },
        { id: 'compatible', createdAtMillis: 2, contentFileExists: true },
      ])
    );
    mocks.commands.storeSafetyReadCheckpoint.mockImplementation(async (_store, id: string) =>
      mocks.ok(contents[id])
    );

    await run();

    expect(JSON.parse(mocks.files['event_log.dat']).EVENT_LOG.logs).toEqual(['compatible']);
    expect(mocks.calls).toEqual([
      'prune settings',
      'save event_log',
      'replace event_log.dat',
      'prune event_log',
    ]);
  });

  it('keeps every checkpoint when the store cannot be replaced', async () => {
    mocks.files['event_log.dat'] = eventLog(EVENT_LOG_VERSION + 1);
    mocks.commands.storeSafetyListCheckpoints.mockResolvedValue(
      mocks.ok([{ id: 'compatible', createdAtMillis: 1, contentFileExists: true }])
    );
    mocks.commands.storeSafetyReadCheckpoint.mockResolvedValue(
      mocks.ok(eventLog(EVENT_LOG_VERSION))
    );
    mocks.commands.storeSafetyReplaceStore.mockResolvedValueOnce({
      status: 'error',
      error: 'locked',
    } as never);

    await expect(run()).rejects.toBe('locked');
    expect(mocks.calls).toEqual(['prune settings', 'save event_log']);
  });

  it('keeps every checkpoint when no candidate is viable', async () => {
    mocks.files['event_log.dat'] = eventLog(EVENT_LOG_VERSION + 1);

    await run();

    expect(mocks.calls).toContain('replace event_log.dat');
    expect(mocks.calls).not.toContain('prune event_log');
  });

  it('continues startup when pruning fails', async () => {
    mocks.commands.storeSafetyPruneCheckpoints.mockResolvedValue({
      status: 'error',
      error: 'locked',
    });

    await expect(run()).resolves.toBeUndefined();
    expect(mocks.commands.storeSafetyPruneCheckpoints).toHaveBeenCalledTimes(2);
  });
});
