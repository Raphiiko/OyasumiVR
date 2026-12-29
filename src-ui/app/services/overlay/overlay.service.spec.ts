import { BehaviorSubject, EMPTY } from 'rxjs';
import { describe, expect, it, vi } from 'vitest';
import { OverlayService } from './overlay.service';
import { OverlayStateSyncService } from './overlay-state-sync.service';

vi.mock('@tauri-apps/plugin-log', () => ({ info: vi.fn(), warn: vi.fn() }));
vi.mock('src-ui/app/bindings', () => ({ commands: {} }));

type Args = ConstructorParameters<typeof OverlayService>;
type StateSyncArgs = ConstructorParameters<typeof OverlayStateSyncService>;

/** Stands in for any service whose observables never emit. */
const silent = new Proxy({}, { get: () => EMPTY });
const flush = () => new Promise(process.nextTick);

describe('OverlayService debug translations', () => {
  async function createOverlay() {
    const client = new BehaviorSubject<unknown>(undefined);
    const overlay = new OverlayService(
      {
        overlaySidecarClient: client,
        getOverlaySidecarClient: () => client.value ?? null,
      } as unknown as Args[0],
      { state: EMPTY } as unknown as Args[1],
      { settings: EMPTY } as unknown as Args[2],
      { vrchatProcessActive: EMPTY } as unknown as Args[3]
    );
    await overlay.init();
    const stateSyncArgs = Array(14).fill(silent) as unknown as StateSyncArgs;
    stateSyncArgs[2] = overlay;
    await new OverlayStateSyncService(...stateSyncArgs).init();
    return { client, overlay };
  }

  it('reach every sidecar that starts after they were loaded, before its first state', async () => {
    const { client, overlay } = await createOverlay();
    await overlay.setDebugTranslations({ hello: 'hallo' });

    for (let i = 0; i < 2; i++) {
      const upload = Promise.withResolvers<void>();
      const setDebugTranslations = vi.fn(() => upload.promise);
      const syncState = vi.fn();
      client.next({ setDebugTranslations, syncState });
      await flush();
      expect(setDebugTranslations.mock.calls).toEqual([[{ translations: '{"hello":"hallo"}' }]]);
      expect(syncState).not.toHaveBeenCalled();

      upload.resolve();
      await flush();
      expect(syncState).toHaveBeenCalled();
      client.next(undefined);
    }
  });

  it('do not hold back the state when their upload fails', async () => {
    const { client, overlay } = await createOverlay();
    await overlay.setDebugTranslations({ hello: 'hallo' });
    const syncState = vi.fn();
    client.next({ setDebugTranslations: () => Promise.reject(new Error('refused')), syncState });

    await flush();
    expect(syncState).toHaveBeenCalled();
  });

  it('are stored by a running sidecar before the caller can switch language', async () => {
    const { client, overlay } = await createOverlay();
    const upload = Promise.withResolvers<void>();
    client.next({ setDebugTranslations: () => upload.promise, syncState: vi.fn() });
    let done = false;
    const loading = overlay.setDebugTranslations({ hello: 'hallo' }).then(() => (done = true));

    await flush();
    expect(done).toBe(false);
    upload.resolve();
    await loading;
    expect(done).toBe(true);
  });
});
