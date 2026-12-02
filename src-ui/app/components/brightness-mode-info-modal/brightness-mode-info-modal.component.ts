import { ChangeDetectorRef, Component, OnInit } from '@angular/core';
import { takeUntilDestroyed } from '@angular/core/rxjs-interop';
import { combineLatest, distinctUntilChanged, map } from 'rxjs';
import { BaseModalComponent } from '../base-modal/base-modal.component';
import { fadeUp } from '../../utils/animations';
import { HardwareBrightnessControlService } from '../../services/brightness-control/hardware-brightness-control.service';
import { DeviceManagerService } from '../../services/device-manager.service';
import { OpenVRService } from '../../services/openvr.service';

export interface BrightnessModeInfoModalInputModel {
  advancedMode: boolean;
}

/** Simple value below which the demo hands dimming over from hardware to software. */
const DEMO_HARDWARE_MIN = 50;

type HardwareSupport = 'SUPPORTED' | 'NO_HEADSET' | 'UNSUPPORTED';

@Component({
  selector: 'app-brightness-mode-info-modal',
  templateUrl: './brightness-mode-info-modal.component.html',
  styleUrls: ['./brightness-mode-info-modal.component.scss'],
  animations: [fadeUp()],
  standalone: false,
})
export class BrightnessModeInfoModalComponent
  extends BaseModalComponent<BrightnessModeInfoModalInputModel, void>
  implements OnInit, BrightnessModeInfoModalInputModel
{
  protected readonly hardwareMin = DEMO_HARDWARE_MIN;
  protected readonly pixels = Array.from({ length: 24 }, (_, i) => ({
    x: 8 + (i % 6) * 8.3,
    y: 8 + Math.floor(i / 6) * 7.2,
  }));

  advancedMode = false;
  protected tab: 'SIMPLE' | 'ADVANCED' = 'SIMPLE';
  protected hasHardware = true;
  protected simpleValue = 100;
  protected advancedHardware = 100;
  protected advancedSoftware = 100;
  protected support: HardwareSupport = 'NO_HEADSET';
  protected hmdId: string | null = null;

  constructor(
    hardwareBrightness: HardwareBrightnessControlService,
    deviceManager: DeviceManagerService,
    openvr: OpenVRService,
    private cdr: ChangeDetectorRef
  ) {
    super();
    // the drivers only serve a connected HMD, so a disconnected one counts as no headset
    const connectedHmdId = openvr.devices.pipe(
      map((devices) => devices.find((d) => d.index === 0 && d.class === 'HMD' && d.isConnected)),
      map((hmd) => (hmd ? deviceManager.getIdForOpenVRDevice(hmd) : null)),
      distinctUntilChanged()
    );
    combineLatest([hardwareBrightness.driverIsAvailable, connectedHmdId])
      .pipe(takeUntilDestroyed())
      .subscribe(([available, hmdId]) => this.onHeadsetChange(available, hmdId));
  }

  ngOnInit() {
    this.tab = this.advancedMode ? 'ADVANCED' : 'SIMPLE';
  }

  /** Starts the demo on what the connected headset can do. */
  private onHeadsetChange(driverAvailable: boolean, hmdId: string | null) {
    this.hmdId = hmdId;
    if (driverAvailable) this.support = 'SUPPORTED';
    else this.support = hmdId ? 'UNSUPPORTED' : 'NO_HEADSET';
    this.hasHardware = this.support !== 'UNSUPPORTED';
    this.cdr.markForCheck();
  }

  /** Hardware value the demo shows, or null when the demo headset has no hardware control. */
  protected get hardware(): number | null {
    if (!this.hasHardware) return null;
    if (this.tab === 'ADVANCED') return this.advancedHardware;
    return Math.max(this.simpleValue, this.hardwareMin);
  }

  protected get software(): number {
    if (this.tab === 'ADVANCED') return this.advancedSoftware;
    if (!this.hasHardware) return this.simpleValue;
    if (this.simpleValue >= this.hardwareMin) return 100;
    return (this.simpleValue / this.hardwareMin) * 100;
  }

  protected readonly explanationKeys = [
    'simple',
    'simpleNoHardware',
    'advanced',
    'advancedNoHardware',
  ].map((key) => `brightness-automations.modeInfoModal.${key}`);

  protected get explanationKey(): string {
    const key = this.tab === 'ADVANCED' ? 'advanced' : 'simple';
    const suffix = this.hasHardware ? '' : 'NoHardware';
    return `brightness-automations.modeInfoModal.${key}${suffix}`;
  }

  protected get pixelOpacity(): number {
    const hardware = this.hardware;
    if (hardware === null) return 0.15;
    // spread the dimming over the demo's hardware range, so its lowest value looks clearly dark
    return 0.2 + 0.8 * ((hardware - this.hardwareMin) / (100 - this.hardwareMin));
  }

  protected get shadeOpacity(): number {
    return (1 - this.software / 100) * 0.9;
  }
}
