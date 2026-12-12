import { Component, computed } from '@angular/core';
import { fadeUp } from '../../utils/animations';
import { BaseModalComponent } from 'src-ui/app/components/base-modal/base-modal.component';
import { LANGUAGES } from 'src-ui/app/globals';
import { cnComplianceApplied } from 'src-ui/app/cn-compliance';
import { AppSettingsService } from '../../services/app-settings.service';

@Component({
  selector: 'app-language-select-modal',
  templateUrl: './language-select-modal.component.html',
  styleUrls: ['./language-select-modal.component.scss'],
  animations: [fadeUp()],
  standalone: false,
})
export class LanguageSelectModalComponent extends BaseModalComponent<void, void> {
  readonly languages = computed(() => {
    // China compliance can swap the flags in LANGUAGES in place while the popup is open
    cnComplianceApplied();
    return [...LANGUAGES];
  });

  constructor(private settingsService: AppSettingsService) {
    super();
  }

  async selectLanguage(language: { code: string; label: string; flag?: string }) {
    this.settingsService.updateSettings({ userLanguage: language.code, userLanguagePicked: true });
    await this.close();
  }
}
