import '@angular/compiler';
import { Injector, runInInjectionContext } from '@angular/core';
import { BehaviorSubject } from 'rxjs';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { AppSettingsService } from '../../app-settings.service';
import { DebugReportService } from '../../debug-report.service';
import { ExternalLinkService } from '../../external-link.service';
import { MessageCenterService, MessageItem } from '../message-center.service';
import { OverlaySidecarMessageMonitor } from './overlay-sidecar-message-monitor';

const listeners = vi.hoisted(() => ({
  started: (_: { payload: number }) => {},
  stopped: (_: { payload: boolean }) => {},
}));

vi.mock('src-ui/app/bindings', () => ({
  events: {
    overlaySidecarStartedEvent: {
      listen: async (listener: typeof listeners.started) => (listeners.started = listener),
    },
    overlaySidecarStoppedEvent: {
      listen: async (listener: typeof listeners.stopped) => (listeners.stopped = listener),
    },
  },
}));
vi.mock('../../app-settings.service', () => ({ AppSettingsService: class {} }));
vi.mock('../../debug-report.service', () => ({ DebugReportService: class {} }));
vi.mock('../../external-link.service', () => ({ ExternalLinkService: class {} }));
vi.mock('../message-center.service', () => ({ MessageCenterService: class {} }));

describe('OverlaySidecarMessageMonitor', () => {
  let messages: Map<string, MessageItem>;
  let settings: BehaviorSubject<{ overlayGpuAcceleration: boolean }>;

  const warned = () => messages.has('overlaySidecarKeepsFailing');
  const startAndStop = (unexpected: boolean) => {
    listeners.started({ payload: 1 });
    listeners.stopped({ payload: unexpected });
    return warned();
  };

  beforeEach(async () => {
    vi.useFakeTimers();
    messages = new Map();
    settings = new BehaviorSubject({ overlayGpuAcceleration: true });
    const messageCenter = {
      addMessage: (message: MessageItem) => messages.set(message.id, message),
      removeMessage: (id: string) => messages.delete(id),
    } as unknown as MessageCenterService;
    const injector = Injector.create({
      providers: [
        {
          provide: AppSettingsService,
          useValue: { settings },
        },
        { provide: DebugReportService, useValue: {} },
        { provide: ExternalLinkService, useValue: {} },
      ],
    });
    const monitor = runInInjectionContext(
      injector,
      () => new OverlaySidecarMessageMonitor(messageCenter)
    );
    await monitor.init();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it.each([
    ['warns once the sidecar has died three times', true, [false, false, true]],
    ['stays quiet when the sidecar is stopped on purpose', false, [false, false, false]],
  ])('%s', (_, unexpected, expected) => {
    expect(expected.map(() => startAndStop(unexpected))).toEqual(expected);
  });

  it('counts from zero again after the GPU acceleration setting changes', () => {
    startAndStop(true);
    startAndStop(true);
    settings.next({ overlayGpuAcceleration: false });
    expect([startAndStop(true), startAndStop(true), startAndStop(true)]).toEqual([
      false,
      false,
      true,
    ]);
  });
});
