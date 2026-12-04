import { BehaviorSubject } from 'rxjs';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { OpenVRService } from './openvr.service';
import type { OVRDevice } from '../models/ovr-device';
import { OpenhouseService } from './openhouse.service';
import { ToastService } from './toast.service';

const invoke = vi.hoisted(() => vi.fn());

vi.mock('@tauri-apps/api/core', () => ({ invoke }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock('@tauri-apps/plugin-log', () => ({ info: vi.fn(), error: vi.fn(), warn: vi.fn() }));

const doormanTracker: OVRDevice = {
  index: 4,
  class: 'GenericTracker',
  role: 'Invalid',
  battery: 0.7,
  pose: null,
  serialNumber: 'TRACKER-DOORMAN',
  dongleId: 'OHDG-1234ABCD',
  powerMethod: 'Doorman',
  isConnected: true,
  canPowerOff: true,
  isTurningOff: false,
};

function createService(devices: OVRDevice[] = [doormanTracker]) {
  const devices$ = new BehaviorSubject<OVRDevice[]>(devices);
  const openvr = {
    devices: devices$.asObservable(),
    setTurningOff: vi.fn(),
  } as unknown as OpenVRService;
  const toasts = new ToastService();
  const service = new OpenhouseService(openvr, toasts);
  return { service, openvr, devices$, toasts };
}

describe('OpenhouseService', () => {
  beforeEach(() => {
    invoke.mockReset();
  });

  it('powers off the live Doorman device index via openhouse and marks it busy', async () => {
    const { service, openvr } = createService([{ ...doormanTracker, index: 9 }]);
    invoke.mockResolvedValueOnce(null);

    const dispatched = await service.turnOffDevices([doormanTracker]);

    expect(dispatched).toEqual([{ ...doormanTracker, index: 9 }]);
    expect(invoke).toHaveBeenCalledExactlyOnceWith('openvr_power_off_openhouse_device', {
      deviceIndex: 9,
    });
    expect(openvr.setTurningOff).toHaveBeenCalledExactlyOnceWith(9, true);
  });

  it('ignores disconnected Doorman devices without showing a failure toast', async () => {
    const disconnected: OVRDevice = { ...doormanTracker, isConnected: false };
    const { service, openvr, toasts } = createService([disconnected]);
    const showToast = vi.spyOn(toasts, 'show');

    const dispatched = await service.turnOffDeviceForUser(doormanTracker, 'Hip');

    expect(dispatched).toEqual([]);
    expect(invoke).not.toHaveBeenCalled();
    expect(openvr.setTurningOff).not.toHaveBeenCalled();
    expect(showToast).not.toHaveBeenCalled();
  });

  it('sends one request for overlapping Doorman presses and hides the second press toast', async () => {
    const called = Promise.withResolvers<void>();
    const pending = Promise.withResolvers<null>();
    const { service, toasts } = createService();
    invoke.mockImplementation(() => {
      called.resolve();
      return pending.promise;
    });
    const showToast = vi.spyOn(toasts, 'show');

    const first = service.turnOffDeviceForUser(doormanTracker, 'Hip');
    const sameTurn = service.turnOffDeviceForUser(doormanTracker, 'Hip');
    await called.promise;
    const whileInFlight = service.turnOffDeviceForUser(doormanTracker, 'Hip');

    expect(await sameTurn).toEqual([]);
    expect(await whileInFlight).toEqual([]);

    pending.resolve(null);
    expect(await first).toEqual([doormanTracker]);
    expect(invoke).toHaveBeenCalledOnce();
    expect(showToast).not.toHaveBeenCalled();
  });

  it('shows only one failure toast when same-turn presses hit an immediate IPC failure', async () => {
    const { service, toasts } = createService();
    invoke.mockRejectedValueOnce(new Error('ipc closed'));
    const showToast = vi.spyOn(toasts, 'show');

    const results = await Promise.all([
      service.turnOffDeviceForUser(doormanTracker, 'Hip'),
      service.turnOffDeviceForUser(doormanTracker, 'Hip'),
    ]);

    expect(results).toEqual([[], []]);
    expect(invoke).toHaveBeenCalledOnce();
    expect(showToast).toHaveBeenCalledOnce();
  });

  it.each([
    ['a driver error reply', 'not a device that can be powered off'],
    ['an unexpected IPC Error', new Error('ipc closed')],
  ] as const)(
    'leaves the device unbusy, shows the openhouse toast, and allows retry after %s',
    async (_, failure) => {
      const { service, openvr, toasts } = createService();
      invoke.mockRejectedValueOnce(failure).mockResolvedValueOnce(null);
      const showToast = vi.spyOn(toasts, 'show');

      const failed = await service.turnOffDeviceForUser(doormanTracker, 'Hip');

      expect(failed).toEqual([]);
      expect(openvr.setTurningOff).not.toHaveBeenCalled();
      expect(showToast).toHaveBeenCalledExactlyOnceWith(
        expect.objectContaining({
          type: 'error',
          message: 'toasts.devicePower.turnOffFailed.openhouseDriverFailed',
        })
      );

      const retried = await service.turnOffDeviceForUser(doormanTracker, 'Hip');
      expect(retried).toEqual([doormanTracker]);
      expect(invoke).toHaveBeenCalledTimes(2);
      expect(openvr.setTurningOff).toHaveBeenCalledExactlyOnceWith(4, true);
    }
  );

  it('skips marking the index busy when a different device replaces it mid-request', async () => {
    const called = Promise.withResolvers<void>();
    const pending = Promise.withResolvers<null>();
    const { service, openvr, devices$ } = createService();
    invoke.mockImplementation(() => {
      called.resolve();
      return pending.promise;
    });

    const request = service.turnOffDevices([doormanTracker]);
    await called.promise;
    devices$.next([{ ...doormanTracker, serialNumber: 'OTHER-DEVICE' }]);
    pending.resolve(null);

    expect(await request).toEqual([doormanTracker]);
    expect(openvr.setTurningOff).not.toHaveBeenCalled();
  });
});
