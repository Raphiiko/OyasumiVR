import { signal } from '@angular/core';
import { commands, events } from 'src-ui/app/bindings';
import { LANGUAGES } from './globals';
import translationContributorData from '../../docs/translation_contributors.json';

/** Turns true once the flags in LANGUAGES are swapped, which can happen after startup. */
export const cnComplianceApplied = signal(false);

export async function initCnCompliance() {
  // The marker file answers on its own, but the Steam China launcher check only answers once
  // Steamworks has finished initializing. Listen first, so a start during the first check counts.
  await events.steamworksReadyEvent.listen(() => applyCnCompliance());
  await applyCnCompliance();
}

async function applyCnCompliance() {
  if (cnComplianceApplied()) return;
  if (!(await commands.cnComplianceMode())) return;
  LANGUAGES.filter((language) => language.flag === 'tw').forEach(
    (language) => (language.flag = 'hk')
  );
  const contributors: Array<{ langCode: string; flagCode?: string }> = translationContributorData;
  contributors.forEach((contributor) => {
    if (contributor.flagCode === 'tw') contributor.flagCode = 'hk';
    if (contributor.langCode === 'tw') contributor.langCode = 'hk';
  });
  cnComplianceApplied.set(true);
}
