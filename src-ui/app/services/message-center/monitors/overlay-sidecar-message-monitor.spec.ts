import '@angular/compiler';
import { Injector, runInInjectionContext } from '@angular/core';
import { BehaviorSubject } from 'rxjs';
import { beforeEach, describe, expect, it, vi } from 'vitest';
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

  beforeEach(async () => {
    messages = new Map();
    const messageCenter = {
      addMessage: (message: MessageItem) => messages.set(message.id, message),
      removeMessage: (id: string) => messages.delete(id),
    } as unknown as MessageCenterService;
    const injector = Injector.create({
      providers: [
        {
          provide: AppSettingsService,
          useValue: { settings: new BehaviorSubject({ overlayGpuAcceleration: true }) },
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

  it.each([
    ['warns when the sidecar keeps dying', true],
    ['stays quiet when the sidecar is stopped on purpose', false],
  ])('%s', (_, unexpected) => {
    vi.useFakeTimers();
    try {
      for (let i = 0; i < 3; i++) {
        listeners.started({ payload: 1 });
        listeners.stopped({ payload: unexpected });
      }
      expect(messages.has('overlaySidecarKeepsFailing')).toBe(unexpected);
    } finally {
      vi.useRealTimers();
    }
  });
});
