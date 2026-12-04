import { Injectable } from '@angular/core';
import { firstValueFrom } from 'rxjs';
import { error, info } from '@tauri-apps/plugin-log';
import { commands } from 'src-ui/app/bindings';
import { OVRDevice } from '../models/ovr-device';
import { OpenVRService } from './openvr.service';
import { ToastService } from './toast.service';

type TurnOffOutcome = 'dispatched' | 'skipped' | 'failed';

/** Powers off devices connected through openhouse Doorman dongles. */
@Injectable({
  providedIn: 'root',
})
export class OpenhouseService {
  /** Serials of Doorman devices whose driver power-off request is in flight. */
  private readonly turnOffsInFlight = new Set<string>();

  constructor(
    private openvr: OpenVRService,
    private toasts: ToastService
  ) {}

  /** Turns off the Doorman devices among these devices, and ignores the rest. */
  async turnOffDevices(ovrDevices: OVRDevice[]): Promise<OVRDevice[]> {
    const results = await this.dispatchTurnOffs(ovrDevices);
    return results.filter((entry) => entry.outcome === 'dispatched').map((entry) => entry.device);
  }

  /** Turns off one Doorman device for a user action, and shows a toast when the driver fails. */
  async turnOffDeviceForUser(ovrDevice: OVRDevice, deviceName: string): Promise<OVRDevice[]> {
    const serial = ovrDevice.serialNumber ?? '';
    // a press while the first request is in flight is no failure
    if (this.turnOffsInFlight.has(serial)) return [];
    const results = await this.dispatchTurnOffs([ovrDevice]);
    if (results.some((entry) => entry.outcome === 'failed')) {
      this.toasts.show({
        type: 'error',
        title: { string: 'toasts.devicePower.turnOffFailed.title', values: { name: deviceName } },
        message: 'toasts.devicePower.turnOffFailed.openhouseDriverFailed',
        duration: 6000,
      });
    }
    return results.filter((entry) => entry.outcome === 'dispatched').map((entry) => entry.device);
  }

  private async dispatchTurnOffs(
    ovrDevices: OVRDevice[]
  ): Promise<Array<{ device: OVRDevice; outcome: TurnOffOutcome }>> {
    const serials = new Set(ovrDevices.map((device) => device.serialNumber));
    const devices = (await firstValueFrom(this.openvr.devices)).filter(
      (device) =>
        device.powerMethod === 'Doorman' && device.serialNumber && serials.has(device.serialNumber)
    );
    return Promise.all(
      devices.map(async (device) => ({
        device,
        outcome: await this.turnOffDevice(device),
      }))
    );
  }

  private async turnOffDevice(device: OVRDevice): Promise<TurnOffOutcome> {
    const serial = device.serialNumber;
    if (
      device.powerMethod !== 'Doorman' ||
      !serial ||
      !device.isConnected ||
      !device.canPowerOff ||
      device.isTurningOff ||
      this.turnOffsInFlight.has(serial)
    )
      return 'skipped';
    this.turnOffsInFlight.add(serial);
    info(`[Openhouse] Turning off Doorman device ${device.class}:${serial}`);
    try {
      const result = await commands.openvrPowerOffOpenhouseDevice(device.index);
      if (result.status === 'error') {
        error(
          `[Openhouse] Could not turn off Doorman device ${device.class}:${serial}: ${result.error}`
        );
        return 'failed';
      }
    } catch (e) {
      error(`[Openhouse] Could not turn off Doorman device ${device.class}:${serial}: ${e}`);
      return 'failed';
    } finally {
      this.turnOffsInFlight.delete(serial);
    }
    const current = (await firstValueFrom(this.openvr.devices)).find(
      (candidate) => candidate.index === device.index
    );
    if (current?.serialNumber === serial && current.isConnected) {
      // busy only once accepted: clearing busy on a connected device reads as it powering on
      this.openvr.setTurningOff(device.index, true);
    }
    return 'dispatched';
  }
}
