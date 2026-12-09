import {
  AfterViewInit,
  Component,
  ElementRef,
  computed,
  inject,
  signal,
  viewChild,
} from '@angular/core';
import { TranslocoService } from '@jsverse/transloco';
import { BaseModalComponent } from '../base-modal/base-modal.component';
import { fadeUp } from '../../utils/animations';
import { LANGUAGES } from '../../globals';
import { cnComplianceApplied } from '../../cn-compliance';
import { AppSettingsService } from '../../services/app-settings.service';

interface LanguageOption {
  code: string;
  label: string;
  flag: string;
  /** Name in the active UI language, matched by search even where it is not shown. */
  localName?: string;
  /** False on the active language's own row and where the local name equals the label. */
  showLocalName: boolean;
}

@Component({
  selector: 'app-language-picker-modal',
  templateUrl: './language-picker-modal.component.html',
  styleUrls: ['./language-picker-modal.component.scss'],
  animations: [fadeUp()],
  standalone: false,
})
export class LanguagePickerModalComponent
  extends BaseModalComponent<void, void>
  implements AfterViewInit
{
  private readonly settingsService = inject(AppSettingsService);
  private readonly transloco = inject(TranslocoService);
  private readonly searchInput = viewChild<ElementRef<HTMLInputElement>>('searchInput');
  readonly currentCode = this.settingsService.settingsSync.userLanguage;
  private readonly activeLang = this.transloco.getActiveLang();
  private readonly names = new Intl.DisplayNames([toLocale(this.activeLang)], {
    type: 'language',
  });
  readonly options = computed<LanguageOption[]>(() => {
    // China compliance can swap the flags in LANGUAGES in place while the picker is open
    cnComplianceApplied();
    return LANGUAGES.map((language) => {
      const localName = this.names.of(toLocale(language.code));
      return {
        code: language.code,
        label: language.label,
        flag: language.flag ?? language.code,
        localName,
        // Intl names a language in its own locale differently from our label, such as "français"
        showLocalName:
          !!localName && language.code !== this.activeLang && localName !== language.label,
      };
    });
  });
  readonly query = signal('');
  readonly filteredOptions = computed(() => {
    const query = this.query().trim().toLowerCase();
    if (!query) return this.options();
    return this.options().filter((option) =>
      [option.label, option.localName, option.code].some((text) =>
        text?.toLowerCase().includes(query)
      )
    );
  });

  ngAfterViewInit() {
    this.searchInput()?.nativeElement.focus();
  }

  async select(option: LanguageOption) {
    if (option.code !== this.currentCode) {
      this.settingsService.updateSettings({ userLanguage: option.code });
    }
    await this.close();
  }

  /** Ignores the Enter that commits an IME composition, and Enter before anything is typed. */
  selectFirstMatch(event: Event) {
    if ((event as KeyboardEvent).isComposing || !this.query().trim()) return;
    const option = this.filteredOptions()[0];
    if (option) void this.select(option);
  }
}

/** Maps OyasumiVR's language codes to BCP 47 tags that Intl understands. */
function toLocale(code: string): string {
  return ({ tw: 'zh-Hant', cn: 'zh-Hans' } as Record<string, string>)[code] ?? code;
}
