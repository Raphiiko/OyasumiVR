import '@angular/compiler';
import { DestroyRef, Injector, runInInjectionContext } from '@angular/core';
import { Router } from '@angular/router';
import { BehaviorSubject } from 'rxjs';
import { describe, expect, it, vi } from 'vitest';
import type { OVRDevice, OVRDevicePowerMethod } from '../../../models/ovr-device';
import type { ExecutableReferenceStatus } from '../../../models/settings';
import { ExternalLinkService } from '../../external-link.service';
import { LighthouseConsoleService } from '../../lighthouse-console.service';
import { OpenVRService } from '../../openvr.service';
import { MessageCenterService, MessageItem } from '../message-center.service';
import { LighthouseConsoleMonitor } from './lighthouse-console-monitor';

vi.mock('../../external-link.service', () => ({ ExternalLinkService: class {} }));
vi.mock('../../lighthouse-console.service', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../../lighthouse-console.service')>();
  return {
    LighthouseConsoleService: class {},
    LIGHTHOUSE_CONSOLE_ERROR_STATUSES: actual.LIGHTHOUSE_CONSOLE_ERROR_STATUSES,
  };
});
vi.mock('../../openvr.service', () => ({ OpenVRService: class {} }));
vi.mock('../message-center.service', () => ({ MessageCenterService: class {} }));
vi.mock('@angular/router', () => ({ Router: class {} }));

const MESSAGE_ID = 'lighthouseConsoleError';

function device(powerMethod: OVRDevicePowerMethod, canPowerOff: boolean, battery = 0.8): OVRDevice {
  return {
    index: 1,
    class: 'Controller',
    powerMethod,
    canPowerOff,
    battery,
    isConnected: true,
    isTurningOff: false,
  } as OVRDevice;
}

function start(
  initialStatus: ExecutableReferenceStatus = 'NOT_FOUND',
  initialDevices: OVRDevice[] = []
) {
  const consoleStatus = new BehaviorSubject<ExecutableReferenceStatus>(initialStatus);
  const devices = new BehaviorSubject<OVRDevice[]>(initialDevices);
  const messages = new Map<string, MessageItem>();
  const addMessage = vi.fn((message: MessageItem) => messages.set(message.id, message));
  const removeMessage = vi.fn((id: string) => messages.delete(id));
  const messageCenter = { addMessage, removeMessage } as unknown as MessageCenterService;
  const destroyRef = { onDestroy: () => () => {} } as unknown as DestroyRef;
  const injector = Injector.create({
    providers: [
      { provide: DestroyRef, useValue: destroyRef },
      { provide: ExternalLinkService, useValue: { open: vi.fn() } },
      { provide: LighthouseConsoleService, useValue: { consoleStatus } },
      { provide: OpenVRService, useValue: { devices } },
      { provide: Router, useValue: { navigate: vi.fn() } },
    ],
  });
  const monitor = runInInjectionContext(
    injector,
    () => new LighthouseConsoleMonitor(messageCenter)
  );
  monitor.init();
  return { consoleStatus, devices, messages, addMessage, removeMessage };
}

describe('LighthouseConsoleMonitor', () => {
  it.each([
    ['no OpenVR devices are reported', []],
    ['only a Doorman device is reported', [device('Doorman', true)]],
    ['only a Steam Frame controller is reported', [device('SteamFrame', true)]],
    ['only a device with no power method is reported', [device('None', false)]],
    ['a Lighthouse device cannot power off', [device('Lighthouse', false)]],
  ])('shows no warning when the console fails and %s', (_, initialDevices) => {
    const h = start('NOT_FOUND', initialDevices);
    expect(h.messages.has(MESSAGE_ID)).toBe(false);
  });

  it.each([
    ['NOT_FOUND', true],
    ['PERMISSION_DENIED', true],
    ['INVALID_FILENAME', true],
    ['UNKNOWN_ERROR', true],
    ['INVALID_EXECUTABLE', true],
    ['UNKNOWN', false],
    ['CHECKING', false],
    ['SUCCESS', false],
  ] as const)(
    'sets warning visibility for console status %s to %s when a Lighthouse device can power off',
    (status, expected) => {
      const h = start(status, [device('Doorman', true), device('Lighthouse', true)]);
      expect(h.messages.has(MESSAGE_ID)).toBe(expected);
    }
  );

  it('shows the warning once a powerable Lighthouse device appears', () => {
    const h = start('NOT_FOUND', [device('Doorman', true)]);
    expect(h.messages.has(MESSAGE_ID)).toBe(false);

    h.devices.next([device('Doorman', true), device('Lighthouse', true)]);
    expect(h.messages.get(MESSAGE_ID)).toMatchObject({
      id: MESSAGE_ID,
      type: 'warning',
      hideable: true,
    });
  });

  it.each([
    [
      'the console becomes usable',
      (h: ReturnType<typeof start>) => h.consoleStatus.next('SUCCESS'),
    ],
    [
      'no powerable Lighthouse devices remain',
      (h: ReturnType<typeof start>) => h.devices.next([device('Doorman', true)]),
    ],
    ['SteamVR closes and clears devices', (h: ReturnType<typeof start>) => h.devices.next([])],
  ])('removes a shown warning when %s', (_, clear) => {
    const h = start('NOT_FOUND', [device('Lighthouse', true)]);
    expect(h.messages.has(MESSAGE_ID)).toBe(true);

    clear(h);
    expect(h.messages.has(MESSAGE_ID)).toBe(false);
  });

  it('does not re-post the warning on unrelated device updates', () => {
    const h = start('NOT_FOUND', [device('Lighthouse', true, 0.8)]);
    expect(h.addMessage).toHaveBeenCalledTimes(1);

    h.devices.next([device('Lighthouse', true, 0.79)]);
    expect(h.addMessage).toHaveBeenCalledTimes(1);
  });
});
