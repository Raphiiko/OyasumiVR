import { Injectable } from '@angular/core';
import { AutomationConfigService } from '../automation-config.service';
import { OpenVRService } from '../openvr.service';
import {
  AUTOMATION_CONFIGS_DEFAULT,
  SleepModeDisableOnDevicePowerOnAutomationConfig,
} from '../../models/automations';

import { filter, map } from 'rxjs';
import { SleepService } from '../sleep.service';
import { OVRDevice } from '../../models/ovr-device';
import { info } from '@tauri-apps/plugin-log';

// devices can briefly report as on again right after being turned off
const POWER_ON_IGNORE_AFTER_SLEEP_ENABLE_MS = 5000;

@Injectable({
  providedIn: 'root',
})
export class SleepModeDisableOnDevicePowerOnAutomationService {
  private config: SleepModeDisableOnDevicePowerOnAutomationConfig = structuredClone(
    AUTOMATION_CONFIGS_DEFAULT.SLEEP_MODE_DISABLE_ON_DEVICE_POWER_ON
  );
  private poweredOnDevices: number[] = [];
  private initialized = false;
  private ignorePowerOnUntil = 0;

  constructor(
    private automationConfig: AutomationConfigService,
    private openvr: OpenVRService,
    private sleep: SleepService
  ) {}

  async init() {
    this.automationConfig.configs
      .pipe(map((configs) => configs.SLEEP_MODE_DISABLE_ON_DEVICE_POWER_ON))
      .subscribe((config) => (this.config = config));

    this.sleep.onSleepModeChange
      .pipe(filter(({ mode }) => mode))
      .subscribe(
        () => (this.ignorePowerOnUntil = Date.now() + POWER_ON_IGNORE_AFTER_SLEEP_ENABLE_MS)
      );

    this.openvr.devices.subscribe((devices) => {
      // First initialization to compare against
      if (!this.initialized) {
        this.poweredOnDevices = devices
          .filter((d) => d.isConnected && !d.isTurningOff)
          .map((d) => d.index);
        this.initialized = true;
        return;
      }
      // Get current powered on devices
      const poweredOnDevices: OVRDevice[] = devices.filter((d) => d.isConnected && !d.isTurningOff);
      // Remove devices from cache that are no longer powered on
      this.poweredOnDevices = this.poweredOnDevices.filter((dIndex) => {
        const result = !!poweredOnDevices.find((d) => d.index === dIndex);
        if (!result) {
          const device = devices.find((d) => d.index === dIndex);
          info('[BetaDebug] OVR device powered off: ' + device?.class + ' ' + device?.serialNumber); // TODO: Remove
        }
        return result;
      });
      // Get newly powered on devices
      const newPoweredOnDevices = poweredOnDevices.filter(
        (d) => !this.poweredOnDevices.includes(d.index)
      );
      for (const d of newPoweredOnDevices) {
        info('[BetaDebug] OVR device powered on: ' + d.class + ' ' + d.serialNumber); // TODO: Remove
      }
      // Add them to the powered on devices list
      this.poweredOnDevices.push(...newPoweredOnDevices.map((d) => d.index));
      // If none of the newly powered on devices should trigger this automation, stop here
      if (
        !newPoweredOnDevices.find(
          (d) => this.config.triggerClasses.includes(d.class) && this.openvr.hasHadPowerControl(d)
        )
      )
        return;
      // Ignore power-ons right after sleep mode was enabled
      if (Date.now() < this.ignorePowerOnUntil) return;
      // Disable sleep mode if automation is enabled
      if (this.config.enabled) {
        this.sleep.disableSleepMode({
          type: 'AUTOMATION',
          automation: 'SLEEP_MODE_DISABLE_ON_DEVICE_POWER_ON',
        });
      }
    });
  }
}
