import { Component, OnInit } from '@angular/core';
import { BaseModalComponent } from '../base-modal/base-modal.component';
import { fadeUp } from '../../utils/animations';

export interface BrightnessModeInfoModalInputModel {
  advancedMode: boolean;
}

/** Simple value below which the demo hands dimming over from hardware to software. */
const DEMO_HARDWARE_MIN = 50;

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

  ngOnInit() {
    this.tab = this.advancedMode ? 'ADVANCED' : 'SIMPLE';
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
