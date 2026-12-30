import assert from 'node:assert/strict';
import { it, test } from 'vitest';
import type { MigrationDefinition, Versioned } from './migration-runner.ts';
import {
  applyStoreMigration,
  decideStoreMigration,
  schemaVersionVector,
} from './store-migration.ts';

const migration = (
  targetVersion: number,
  steps: Record<number, (data: Versioned & Record<string, unknown>) => Versioned> = {}
): MigrationDefinition<Versioned> => ({
  targetVersion,
  minimumSupportedVersion: 1,
  steps,
});

const spec = (
  definition: MigrationDefinition<Versioned> = migration(2, {
    1: (data) => ({ ...data, version: 2 }),
  })
) => ({
  storeName: 'settings',
  migrations: { CONFIG: definition },
  defaults: { CONFIG: { version: definition.targetVersion, value: 'default' } },
});

const candidate = (id: string, kind: 'live' | 'snapshot' | 'checkpoint', value: unknown) => ({
  id,
  kind,
  contents: typeof value === 'string' ? value : JSON.stringify(value),
});

test('keeps a current live store unchanged', async () => {
  const decision = await decideStoreMigration(
    [candidate('live', 'live', { CONFIG: { version: 2, value: 'live' } })],
    spec()
  );
  assert.equal(decision.action, 'keep-live');
});

test('keeps a live store whose nested keys are only ordered differently than the defaults', async () => {
  const definition = migration(2);
  definition.normalizeCurrentVersion = (data) => {
    const { version, nested, list } = data as Versioned & Record<string, any>;
    return { version, nested: { a: nested.a, b: nested.b }, list, unset: undefined } as Versioned;
  };
  const decision = await decideStoreMigration(
    [
      candidate('live', 'live', {
        CONFIG: { list: [{ y: 1, x: 2 }], nested: { b: 2, a: 1 }, version: 2 },
      }),
    ],
    spec(definition)
  );
  assert.equal(decision.action, 'keep-live');
});

it.each([
  { difference: 'a missing default', normalize: (data: any) => ({ ...data, added: true }) },
  { difference: 'a changed list order', normalize: (data: any) => ({ ...data, list: [2, 1] }) },
])('checkpoints and installs a normalization with $difference', async ({ normalize }) => {
  const definition = migration(2);
  definition.normalizeCurrentVersion = normalize;
  const live = { CONFIG: { version: 2, list: [1, 2] } };
  const decision = await decideStoreMigration([candidate('live', 'live', live)], spec(definition));
  assert.equal(decision.action, 'install');
  if (decision.action !== 'install') return;
  assert.equal(decision.checkpointLive, true);
  assert.equal(decision.checkpointReason, 'normalization');
  assert.deepEqual(JSON.parse(decision.contents), { CONFIG: normalize(live.CONFIG) });
});

test('keep-live performs no filesystem or UI action', async () => {
  const migrationSpec = spec();
  const decision = await decideStoreMigration(
    [candidate('live', 'live', { CONFIG: { version: 2 } })],
    migrationSpec
  );
  let calls = 0;
  const called = async () => {
    calls++;
  };
  await applyStoreMigration(
    decision,
    { exists: true, parsesAsObject: true, contents: '{}', parsed: {} },
    migrationSpec,
    {
      createCheckpoint: called,
      quarantineStore: called,
      replaceStore: called,
      notifyFallback: called,
    }
  );
  assert.equal(calls, 0);
});

test('checkpoints and installs a forward migration as one store value', async () => {
  const decision = await decideStoreMigration(
    [candidate('live', 'live', { CONFIG: { version: 1, value: 'live' }, KEEP: 7 })],
    spec()
  );
  assert.equal(decision.action, 'install');
  if (decision.action !== 'install') return;
  assert.equal(decision.checkpointLive, true);
  assert.equal(decision.checkpointReason, 'schema-migration');
  assert.deepEqual(JSON.parse(decision.contents), {
    CONFIG: { version: 2, value: 'live' },
    KEEP: 7,
  });
});

test('uses a rolling snapshot after a corrupt live candidate', async () => {
  const decision = await decideStoreMigration(
    [
      candidate('live', 'live', '{'),
      candidate('snapshot', 'snapshot', { CONFIG: { version: 2, value: 'snapshot' } }),
    ],
    spec()
  );
  assert.equal(decision.action, 'install');
  if (decision.action !== 'install') return;
  assert.equal(decision.selectedId, 'snapshot');
  assert.equal(decision.checkpointLive, false);
  assert.equal(decision.quarantineLive, true);
});

test('checkpoints future live bytes before restoring a compatible checkpoint', async () => {
  const decision = await decideStoreMigration(
    [
      candidate('live', 'live', { CONFIG: { version: 3, value: 'beta' } }),
      candidate('release', 'checkpoint', { CONFIG: { version: 2, value: 'release' } }),
    ],
    spec()
  );
  assert.equal(decision.action, 'install');
  if (decision.action !== 'install') return;
  assert.equal(decision.selectedId, 'release');
  assert.equal(decision.checkpointLive, true);
  assert.equal(decision.checkpointReason, 'store-rollback');
});

test('requests no candidate after the first viable one', async () => {
  const requested: string[] = [];
  async function* candidates() {
    for (const [id, version] of [
      ['future', 3],
      ['viable', 2],
      ['older', 2],
    ] as const) {
      requested.push(id);
      yield candidate(id, 'checkpoint', { CONFIG: { version } });
    }
  }
  await decideStoreMigration(candidates(), spec());
  assert.deepEqual(requested, ['future', 'viable']);
});

it.each([
  { live: 'from a newer release', version: 2, value: 1, backup: true, reason: 'store-rollback' },
  { live: 'from a newer release', version: 2, value: 1, backup: false, reason: 'store-rollback' },
  { live: 'that fails to migrate', version: 1, value: null, backup: true, reason: 'invalid-store' },
  {
    live: 'that fails to migrate',
    version: 1,
    value: null,
    backup: false,
    reason: 'invalid-store',
  },
])(
  'saves a live store $live as $reason, with a viable backup: $backup',
  async ({ version, value, backup, reason }) => {
    const definition = migration(1);
    definition.normalizeCurrentVersion = (data) => {
      if ((data as Record<string, unknown>)['value'] === null) throw new Error('broken');
      return data;
    };
    const parsed = { CONFIG: { version, value } };
    const candidates = [candidate('live', 'live', parsed)];
    if (backup) candidates.push(candidate('old', 'checkpoint', { CONFIG: { version: 1 } }));
    const reasons: string[] = [];
    const done = async () => undefined;
    await applyStoreMigration(
      await decideStoreMigration(candidates, spec(definition)),
      { exists: true, parsesAsObject: true, contents: JSON.stringify(parsed), parsed },
      spec(definition),
      {
        createCheckpoint: async (_store, savedReason) => void reasons.push(savedReason),
        quarantineStore: done,
        replaceStore: done,
        notifyFallback: done,
      }
    );
    assert.deepEqual(reasons, [reason]);
  }
);

test('records the version of every versioned key, including keys without a migration', () => {
  assert.deepEqual(
    schemaVersionVector({ CONFIG: { version: 1 }, ADDED_LATER: { version: 2 }, FLAG: true }),
    { CONFIG: 1, ADDED_LATER: 2 }
  );
});

test('leaves out versions that the core cannot store as u32', () => {
  assert.deepEqual(
    schemaVersionVector({
      NEGATIVE: { version: -1 },
      LOWEST: { version: 0 },
      HIGHEST: { version: 4294967295 },
      TOO_HIGH: { version: 4294967296 },
    }),
    { LOWEST: 0, HIGHEST: 4294967295 }
  );
});

test('skips a broken newest checkpoint for an older compatible checkpoint', async () => {
  const decision = await decideStoreMigration(
    [
      candidate('live', 'live', { CONFIG: { version: 3 } }),
      { id: 'newest', kind: 'checkpoint' as const, contents: null },
      candidate('older', 'checkpoint', { CONFIG: { version: 2, value: 'older' } }),
    ],
    spec()
  );
  assert.equal(decision.action, 'install');
  if (decision.action !== 'install') return;
  assert.equal(decision.selectedId, 'older');
});

it.each([
  {
    failureSource: 'a migration',
    makeSpec: () =>
      spec(
        migration(2, {
          1: () => {
            throw new Error('broken migration');
          },
        })
      ),
    live: { CONFIG: { version: 1 } },
    safe: { CONFIG: { version: 2, value: 'safe' } },
  },
  {
    failureSource: 'normalization',
    makeSpec: () => {
      const definition = migration(1);
      definition.normalizeCurrentVersion = (data) => {
        if ((data as Record<string, unknown>)['bad']) throw new Error('broken normalization');
        return data;
      };
      return spec(definition);
    },
    live: { CONFIG: { version: 1, bad: true } },
    safe: { CONFIG: { version: 1, value: 'safe' } },
  },
])('tries the next candidate after $failureSource throws', async ({ makeSpec, live, safe }) => {
  const decision = await decideStoreMigration(
    [candidate('live', 'live', live), candidate('checkpoint', 'checkpoint', safe)],
    makeSpec()
  );
  assert.equal(decision.action, 'install');
  if (decision.action !== 'install') return;
  assert.equal(decision.selectedId, 'checkpoint');
});

test('treats a non-versioned known key as an unviable candidate', async () => {
  const decision = await decideStoreMigration(
    [candidate('live', 'live', { CONFIG: null })],
    spec()
  );
  assert.equal(decision.action, 'install-defaults');
});

test('prefers newer migratable live data over an older current checkpoint', async () => {
  const decision = await decideStoreMigration(
    [
      candidate('live', 'live', { CONFIG: { version: 1, value: 'newer' } }),
      candidate('checkpoint', 'checkpoint', { CONFIG: { version: 2, value: 'older' } }),
    ],
    spec()
  );
  assert.equal(decision.action, 'install');
  if (decision.action !== 'install') return;
  assert.equal(decision.selectedId, 'live');
  assert.equal(JSON.parse(decision.contents).CONFIG.value, 'newer');
});

test('falls back atomically and preserves unversioned live keys when all candidates fail', async () => {
  const migrationSpec = spec();
  const decision = await decideStoreMigration(
    [candidate('live', 'live', { CONFIG: { version: 9 }, KEEP: { enabled: true } })],
    migrationSpec
  );
  assert.equal(decision.action, 'install-defaults');
  if (decision.action !== 'install-defaults') return;
  assert.deepEqual(JSON.parse(decision.contents), {
    KEEP: { enabled: true },
    CONFIG: { version: 2, value: 'default' },
  });

  const calls: string[] = [];
  await applyStoreMigration(
    decision,
    { exists: true, parsesAsObject: true, contents: '{}', parsed: {} },
    migrationSpec,
    {
      createCheckpoint: async () => void calls.push('checkpoint'),
      quarantineStore: async () => void calls.push('quarantine'),
      replaceStore: async () => void calls.push('replace'),
      notifyFallback: async () => void calls.push('notify'),
    }
  );
  assert.deepEqual(calls, ['checkpoint', 'quarantine', 'replace', 'notify']);
});

test('recovers each key independently when no whole-store candidate is viable', async () => {
  const migrationSpec = {
    storeName: 'settings',
    migrations: {
      FIRST: migration(2, { 1: (data) => ({ ...data, version: 2 }) }),
      SECOND: migration(2, { 1: (data) => ({ ...data, version: 2 }) }),
    },
    defaults: {
      FIRST: { version: 2, value: 'first default' },
      SECOND: { version: 2, value: 'second default' },
    },
  };
  const decision = await decideStoreMigration(
    [
      candidate('live', 'live', {
        FIRST: { version: 3, value: 'future' },
        SECOND: { version: 2, value: 'live' },
      }),
      candidate('checkpoint', 'checkpoint', {
        FIRST: { version: 2, value: 'checkpoint' },
        SECOND: { version: 3, value: 'future' },
      }),
    ],
    migrationSpec
  );
  assert.equal(decision.action, 'install-defaults');
  if (decision.action !== 'install-defaults') return;
  assert.deepEqual(JSON.parse(decision.contents), {
    FIRST: { version: 2, value: 'checkpoint' },
    SECOND: { version: 2, value: 'live' },
  });
});

test('leaves an unreadable live store untouched when no backup is viable', async () => {
  const decision = await decideStoreMigration(
    [
      { id: 'live', kind: 'live', contents: null },
      { id: 'snapshot', kind: 'snapshot', contents: null },
    ],
    spec()
  );
  assert.equal(decision.action, 'defer');
  let calls = 0;
  const called = async () => {
    calls++;
  };
  await applyStoreMigration(
    decision,
    { exists: true, parsesAsObject: false, contents: null, parsed: null },
    spec(),
    {
      createCheckpoint: called,
      quarantineStore: called,
      replaceStore: called,
      notifyFallback: called,
    }
  );
  assert.equal(calls, 0);
});

test('blocks replacement when quarantine fails', async () => {
  const migrationSpec = spec();
  const decision = await decideStoreMigration(
    [candidate('live', 'live', { CONFIG: { version: 9 } })],
    migrationSpec
  );
  let replaced = false;
  await assert.rejects(() =>
    applyStoreMigration(
      decision,
      { exists: true, parsesAsObject: true, contents: '{}', parsed: {} },
      migrationSpec,
      {
        createCheckpoint: async () => undefined,
        quarantineStore: async () => {
          throw new Error('locked');
        },
        replaceStore: async () => {
          replaced = true;
        },
        notifyFallback: async () => undefined,
      }
    )
  );
  assert.equal(replaced, false);
});

test('does not expose a partially migrated multi-key candidate', async () => {
  const original = {
    FIRST: { version: 1, value: 'one' },
    SECOND: { version: 1, value: 'two' },
  };
  const migrationSpec = {
    storeName: 'settings',
    migrations: {
      FIRST: migration(2, { 1: (data) => ({ ...data, version: 2 }) }),
      SECOND: migration(2, {
        1: () => {
          throw new Error('second failed');
        },
      }),
    },
    defaults: {
      FIRST: { version: 2, value: 'first default' },
      SECOND: { version: 2, value: 'second default' },
    },
  };
  const decision = await decideStoreMigration([candidate('live', 'live', original)], migrationSpec);
  assert.equal(decision.action, 'install-defaults');
  assert.deepEqual(original, {
    FIRST: { version: 1, value: 'one' },
    SECOND: { version: 1, value: 'two' },
  });
});

test('bootstraps a fresh install without a fallback notice', async () => {
  const migrationSpec = spec();
  const decision = await decideStoreMigration([], migrationSpec);
  assert.equal(decision.action, 'install-defaults');
  if (decision.action !== 'install-defaults') return;
  assert.equal(decision.hadCandidates, false);
  let notified = false;
  await applyStoreMigration(
    decision,
    { exists: false, parsesAsObject: false, contents: null, parsed: null },
    migrationSpec,
    {
      createCheckpoint: async () => undefined,
      quarantineStore: async () => undefined,
      replaceStore: async () => undefined,
      notifyFallback: async () => {
        notified = true;
      },
    }
  );
  assert.equal(notified, false);
});

test('restores the most recent compatible state across an A/B/A/B channel round trip', async () => {
  const releaseA = spec(migration(1));
  const betaB = spec(
    migration(2, {
      1: (data) => ({ ...data, version: 2 }),
    })
  );
  const stateA = { CONFIG: { version: 1, channel: 'release' } };
  const firstBeta = await decideStoreMigration([candidate('live', 'live', stateA)], betaB);
  assert.equal(firstBeta.action, 'install');
  if (firstBeta.action !== 'install') return;
  const stateB = JSON.parse(firstBeta.contents);
  stateB.CONFIG.channel = 'beta-updated';

  const backToA = await decideStoreMigration(
    [candidate('live', 'live', stateB), candidate('checkpoint-a', 'checkpoint', stateA)],
    releaseA
  );
  assert.equal(backToA.action, 'install');
  if (backToA.action !== 'install') return;
  assert.equal(backToA.selectedId, 'checkpoint-a');
  const updatedRelease = JSON.parse(backToA.contents);
  updatedRelease.CONFIG.channel = 'release-updated';

  const backToB = await decideStoreMigration(
    [
      candidate('live', 'live', updatedRelease),
      candidate('snapshot', 'snapshot', stateB),
      candidate('checkpoint-b', 'checkpoint', stateB),
      candidate('checkpoint-a', 'checkpoint', stateA),
    ],
    betaB
  );
  assert.equal(backToB.action, 'install');
  if (backToB.action !== 'install') return;
  assert.equal(backToB.selectedId, 'live');
  assert.equal(JSON.parse(backToB.contents).CONFIG.channel, 'release-updated');
});
