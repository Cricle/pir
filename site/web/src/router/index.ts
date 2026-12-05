import { createRouter, createWebHistory, type RouteRecordRaw } from 'vue-router'
import { i18n, isLocale, type Locale } from '@/i18n'
import { ZH_PREFIX, localeOfPath, stripLocale } from '@/i18n/paths'

/**
 * Six pages, all lazy except the landing one: the first paint should not
 * download the docs reader or the shiki chunk.
 *
 * Every page exists twice — unprefixed (`/docs/cli`, English) and under `/zh`
 * (`/zh/docs/cli`, Chinese). The URL is the source of truth for the language,
 * so a Chinese docs page is a shareable link, the back button undoes a language
 * switch, and a deep link cannot disagree with the chrome around it.
 *
 * English keeps the historical unprefixed paths so README and issue links never
 * break; only Chinese is prefixed.
 */
const pages: RouteRecordRaw[] = [
  {
    path: '/',
    name: 'home',
    component: () => import('@/views/HomeView.vue'),
    meta: { titleKey: 'nav.home' },
  },
  {
    path: '/features',
    name: 'features',
    component: () => import('@/views/FeaturesView.vue'),
    meta: { titleKey: 'nav.features' },
  },
  {
    path: '/docs',
    name: 'docs',
    component: () => import('@/views/DocsIndexView.vue'),
    meta: { titleKey: 'nav.docs' },
  },
  {
    path: '/docs/:slug',
    name: 'doc',
    component: () => import('@/views/DocView.vue'),
    props: true,
    meta: { titleKey: 'nav.docs' },
  },
  {
    path: '/cli',
    name: 'cli',
    component: () => import('@/views/CliView.vue'),
    meta: { titleKey: 'nav.cli' },
  },
  {
    path: '/sdk',
    name: 'sdk',
    component: () => import('@/views/SdkView.vue'),
    meta: { titleKey: 'nav.sdk' },
  },
]

const zhPages: RouteRecordRaw[] = pages.map((page) => ({
  ...page,
  path: page.path === '/' ? ZH_PREFIX : `${ZH_PREFIX}${page.path}`,
  name: `zh-${String(page.name)}`,
}))

const routes: RouteRecordRaw[] = [
  ...pages,
  ...zhPages,
  { path: '/:pathMatch(.*)*', redirect: '/' },
]

export const router = createRouter({
  history: createWebHistory(),
  routes,
  scrollBehavior(to, _from, saved) {
    if (to.hash) {
      return { el: to.hash, top: 88, behavior: 'smooth' }
    }
    return saved ?? { top: 0 }
  },
})

export const LOCALE_STORAGE_KEY = 'pir-site-locale'

/** Last language the reader picked, used only where a link carries no prefix. */
export function storedLocale(): Locale {
  try {
    const stored = window.localStorage.getItem(LOCALE_STORAGE_KEY)
    return isLocale(stored) ? stored : 'en'
  } catch {
    return 'en'
  }
}

/** Switching language writes the choice first so a reload of an unprefixed URL
 * follows the reader; the URL itself always wins while the tab is open. */
export function rememberLocale(next: Locale): void {
  try {
    window.localStorage.setItem(LOCALE_STORAGE_KEY, next)
  } catch {
    // Private mode: the URL still carries the language.
  }
}

/** The route owns the language: chrome and API calls read it from here. */
router.afterEach((to) => {
  const next = localeOfPath(to.path)
  if (i18n.global.locale.value !== next) {
    i18n.global.locale.value = next
  }
  rememberLocale(next)
})

export function stripLocalePrefix(path: string): string {
  return stripLocale(path)
}
