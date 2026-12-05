import { useI18n } from 'vue-i18n'
import type { Localized } from '@/data/features'

/**
 * Resolve a bilingual content string for the active locale.
 *
 * The site's UI chrome lives in the vue-i18n catalogue; long-form content
 * (feature prose, pillar copy) lives next to the facts it describes, so the two
 * languages of one claim sit on adjacent lines and cannot drift apart.
 */
export function useLocalized() {
  const { locale } = useI18n()
  return (value: Localized): string => (locale.value === 'zh' ? value.zh : value.en)
}
