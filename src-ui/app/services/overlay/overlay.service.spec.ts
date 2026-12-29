import { BehaviorSubject, EMPTY } from 'rxjs';
import { describe, expect, it, vi } from 'vitest';
import { OverlayService } from './overlay.service';

vi.mock('@tauri-apps/plugin-log', () => ({ info: vi.fn(), warn: vi.fn() }));
vi.mock('src-ui/app/bindings', () => ({ commands: {} }));

type Args = ConstructorParameters<typeof OverlayService>;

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
    return { client, overlay };
  }

  it('reach every sidecar that starts after they were loaded', async () => {
    const { client, overlay } = await createOverlay();
    await overlay.setDebugTranslations({ hello: 'hallo' });

    for (let i = 0; i < 2; i++) {
      const setDebugTranslations = vi.fn();
      client.next({ setDebugTranslations });
      expect(setDebugTranslations.mock.calls).toEqual([[{ translations: '{"hello":"hallo"}' }]]);
      client.next(undefined);
    }
  });

  it('are stored by a running sidecar before the caller can switch language', async () => {
    const { client, overlay } = await createOverlay();
    const upload = Promise.withResolvers<void>();
    client.next({ setDebugTranslations: () => upload.promise });
    let done = false;
    const loading = overlay.setDebugTranslations({ hello: 'hallo' }).then(() => (done = true));

    await new Promise(process.nextTick);
    expect(done).toBe(false);
    upload.resolve();
    await loading;
    expect(done).toBe(true);
  });
});
