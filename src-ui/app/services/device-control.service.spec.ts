import { BehaviorSubject } from 'rxjs';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { AppSettingsService } from './app-settings.service';
import type { OpenVRService } from './openvr.service';
import type { SteamFrameService } from './steam-frame/steam-frame.service';
import { APP_SETTINGS_DEFAULT, type AppSettings } from '../models/settings';
import type { OVRDevice } from '../models/ovr-device';
import { DeviceControlService } from './device-control.service';
import { LighthouseConsoleService } from './lighthouse-console.service';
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

async function createService(devices: OVRDevice[] = [doormanTracker]) {
  const settings = new BehaviorSubject<AppSettings>({
    ...APP_SETTINGS_DEFAULT,
    lighthouseConsolePath: '',
  });
  const appSettings = {
    settings: settings.asObservable(),
    updateSettings: vi.fn((patch: Partial<AppSettings>) =>
      settings.next({ ...settings.value, ...patch })
    ),
  } as unknown as AppSettingsService;
  const openvr = {
    devices: new BehaviorSubject<OVRDevice[]>(devices).asObservable(),
    setTurningOff: vi.fn(),
  } as unknown as OpenVRService;
  const toasts = new ToastService();
  const lighthouseConsole = new LighthouseConsoleService(appSettings, openvr, toasts);
  const initialized = Promise.withResolvers<void>();
  const subscription = lighthouseConsole.consoleStatus.subscribe((status) => {
    if (status === 'NOT_FOUND') initialized.resolve();
  });
  await initialized.promise;
  subscription.unsubscribe();
  const openhouse = new OpenhouseService(openvr, toasts);
  const steamFrame = {
    turnOffDevices: vi.fn(async () => []),
    turnOffDeviceForUser: vi.fn(async () => []),
  } as unknown as SteamFrameService;
  const service = new DeviceControlService(lighthouseConsole, openhouse, steamFrame, openvr);
  invoke.mockReset();
  return { service, openvr };
}

describe('DeviceControlService routing', () => {
  beforeEach(() => {
    invoke.mockReset();
  });

  it('routes Doorman devices to OpenhouseService even without a working Lighthouse console', async () => {
    const { service } = await createService();
    invoke.mockResolvedValue(null);

    expect(await service.turnOffDevices([doormanTracker])).toEqual([doormanTracker]);
    expect(await service.turnOffDeviceForUser(doormanTracker, 'Hip')).toEqual([doormanTracker]);
    expect(invoke.mock.calls).toEqual([
      ['openvr_power_off_openhouse_device', { deviceIndex: 4 }],
      ['openvr_power_off_openhouse_device', { deviceIndex: 4 }],
    ]);
  });
});
