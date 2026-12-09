import { signal } from '@angular/core';
import { commands, events } from 'src-ui/app/bindings';
import { LANGUAGES } from './globals';
import translationContributorData from '../../docs/translation_contributors.json';

let applied = false;

/** Turns true once the flags in LANGUAGES are swapped, which can happen after startup. */
export const cnComplianceApplied = signal(false);

export async function initCnCompliance() {
  await applyCnCompliance();
  // The marker file answers on its own, but the Steam China launcher check only answers once
  // Steamworks has finished initializing.
  await events.steamworksReadyEvent.listen(() => applyCnCompliance());
}

async function applyCnCompliance() {
  if (applied) return;
  if (!(await commands.cnComplianceMode())) return;
  applied = true;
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
