import { createI18n } from 'vue-i18n'
import en from './locales/en'
import zh from './locales/zh'

export type Locale = 'en' | 'zh'

export const LOCALES: Locale[] = ['en', 'zh']

export function isLocale(value: unknown): value is Locale {
  return value === 'en' || value === 'zh'
}

/*
 * The default locale is English, matching the repository's docs and README.
 * Persistence is handled by `useStorage` in App.vue, which also mirrors the
 * choice onto <html lang>.
 */
export const i18n = createI18n({
  legacy: false,
  locale: 'en',
  fallbackLocale: 'en',
  messages: { en, zh },
  missingWarn: false,
  fallbackWarn: false,
})

export const localeLabels: Record<Locale, string> = {
  en: 'EN',
  zh: '中文',
}
