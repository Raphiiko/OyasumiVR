import { DestroyRef, inject } from '@angular/core';
import { takeUntilDestroyed } from '@angular/core/rxjs-interop';
import { Router } from '@angular/router';
import { combineLatest, distinctUntilChanged, map } from 'rxjs';
import { MessageCenterService } from '../message-center.service';
import { MessageMonitor } from './message-monitor';
import {
  LIGHTHOUSE_CONSOLE_ERROR_STATUSES,
  LighthouseConsoleService,
} from '../../lighthouse-console.service';
import { ExternalLinkService } from '../../external-link.service';
import { OpenVRService } from '../../openvr.service';

const MESSAGE_ID = 'lighthouseConsoleError';

export class LighthouseConsoleMonitor extends MessageMonitor {
  private externalLink = inject(ExternalLinkService);
  private destroyRef = inject(DestroyRef);
  private lighthouseConsole = inject(LighthouseConsoleService);
  private openvr = inject(OpenVRService);
  private router = inject(Router);

  constructor(messageCenter: MessageCenterService) {
    super(messageCenter);
  }

  public init(): void {
    combineLatest([this.lighthouseConsole.consoleStatus, this.openvr.devices])
      .pipe(
        map(
          ([status, devices]) =>
            LIGHTHOUSE_CONSOLE_ERROR_STATUSES.includes(status) &&
            devices.some((device) => device.powerMethod === 'Lighthouse' && device.canPowerOff)
        ),
        distinctUntilChanged(),
        takeUntilDestroyed(this.destroyRef)
      )
      .subscribe((showWarning) => this.update(showWarning));
  }

  private update(showWarning: boolean) {
    if (!showWarning) {
      this.messageCenter.removeMessage(MESSAGE_ID);
      return;
    }
    this.messageCenter.addMessage({
      id: MESSAGE_ID,
      type: 'warning',
      title: 'message-center.messages.lighthouseConsoleError.title',
      message: 'message-center.messages.lighthouseConsoleError.message',
      hideable: true,
      actions: [
        {
          label: 'message-center.actions.moreInfo',
          action: () =>
            this.externalLink.open(
              'https://raphii.co/oyasumivr/hidden/troubleshooting/lighthouse-console-unavailable/'
            ),
        },
        {
          label: 'message-center.actions.configure',
          action: () => {
            this.router.navigate(['/dashboard/settings/general']);
            this.messageCenter.toggle();
          },
        },
      ],
    });
  }
}
