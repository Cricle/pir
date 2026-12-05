import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import type { Locale } from '@/i18n'

/**
 * The locale is part of the URL, not only of client state: `/zh/docs/cli` is a
 * shareable Chinese page, `/docs/cli` is the English one. That is also what
 * makes "switch language" a route change instead of a silent re-render, so the
 * back button behaves the way readers expect.
 *
 * Only `zh` is prefixed. English keeps the historical unprefixed paths so
 * existing links (README, issues, release notes) never break.
 */
export const ZH_PREFIX = '/zh'

export function stripLocale(path: string): string {
  if (path === ZH_PREFIX) return '/'
  if (path.startsWith(`${ZH_PREFIX}/`)) return path.slice(ZH_PREFIX.length)
  return path
}

export function localeOfPath(path: string): Locale {
  return path === ZH_PREFIX || path.startsWith(`${ZH_PREFIX}/`) ? 'zh' : 'en'
}

export function localizedPath(path: string, locale: Locale): string {
  const clean = stripLocale(path)
  if (locale !== 'zh') return clean
  return clean === '/' ? ZH_PREFIX : `${ZH_PREFIX}${clean}`
}

/** `path('/docs/cli')` → `/docs/cli` or `/zh/docs/cli`, following the UI locale. */
export function useLocalePath() {
  const { locale } = useI18n()
  return (path: string): string =>
    localizedPath(path, locale.value === 'zh' ? 'zh' : 'en')
}

/** The current path with the locale prefix removed; used when toggling locale. */
export function useCurrentBasePath() {
  return computed(() => {
    const { locale } = useI18n()
    return (path: string): string => localizedPath(path, locale.value === 'zh' ? 'zh' : 'en')
  })
}
