import { ChangeDetectorRef, Component } from '@angular/core';
import {
  BrightnessModeInfoModalComponent,
  BrightnessModeInfoModalInputModel,
} from '../brightness-mode-info-modal/brightness-mode-info-modal.component';
import { BrightnessAutomationsConfig } from '../../models/automations';
import { ModalService } from '../../services/modal.service';
import { AutomationConfigService } from '../../services/automation-config.service';
import { takeUntilDestroyed } from '@angular/core/rxjs-interop';
import { hshrink } from '../../utils/animations';

@Component({
  selector: 'app-brightness-advanced-mode-toggle',
  templateUrl: './brightness-advanced-mode-toggle.component.html',
  styleUrl: './brightness-advanced-mode-toggle.component.scss',
  animations: [hshrink()],
  standalone: false,
})
export class BrightnessAdvancedModeToggleComponent {
  advancedMode = false;

  constructor(
    private modalService: ModalService,
    private automationConfigService: AutomationConfigService,
    private cdr: ChangeDetectorRef
  ) {
    this.automationConfigService.configs.pipe(takeUntilDestroyed()).subscribe((configs) => {
      this.advancedMode = configs.BRIGHTNESS_AUTOMATIONS.advancedMode;
      this.cdr.markForCheck();
    });
  }
  showModeInfoModal() {
    this.modalService
      .addModal<BrightnessModeInfoModalInputModel, void>(BrightnessModeInfoModalComponent, {
        advancedMode: this.advancedMode,
      })
      .subscribe();
  }

  async toggleAdvancedMode() {
    await this.automationConfigService.updateAutomationConfig<BrightnessAutomationsConfig>(
      'BRIGHTNESS_AUTOMATIONS',
      { advancedMode: !this.advancedMode }
    );
  }
}
