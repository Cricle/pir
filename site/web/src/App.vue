<script setup lang="ts">
import { computed, watch, watchEffect } from 'vue'
import { useRoute } from 'vue-router'
import { useI18n } from 'vue-i18n'
import { useStorage } from '@vueuse/core'
import {
  NConfigProvider,
  NDialogProvider,
  NMessageProvider,
  darkTheme,
  enUS,
  zhCN,
  dateEnUS,
  dateZhCN,
  type GlobalThemeOverrides,
} from 'naive-ui'
import SiteHeader from '@/components/layout/SiteHeader.vue'
import SiteFooter from '@/components/layout/SiteFooter.vue'
import ScrollProgress from '@/components/layout/ScrollProgress.vue'
import { motionEnabled } from '@/composables/useMotion'

const { t, locale } = useI18n()
const route = useRoute()

// Theme is the only global state that is not in the URL — the router keeps the
// locale in sync with the path (see router/index.ts), so `locale` here is a
// read-only view of the current route.
const isDark = useStorage<boolean>('pir-site-dark', true)

/**
 * A route change fades the page up. The key is the path, so switching between
 * two docs transitions, and so does a locale switch (which changes the path).
 *
 * The transition is only used when the renderer can actually run one. Vue's
 * `<Transition>` ends a leave via `requestAnimationFrame`; if frames never
 * arrive the leaving page stays mounted forever and `mode="out-in"` never
 * mounts the incoming one, which presents as "clicking a link does nothing".
 * With no transition the keyed component still swaps, it just swaps at once.
 */
const routeKey = computed(() => route.path)
const useTransition = computed(() => motionEnabled.value)
const transitionName = computed(() => (useTransition.value ? 'page' : 'none'))

// Keep <html lang> and the theme attribute in sync with the app state, so the
// inline bootstrap script in index.html and the running app never disagree.
watchEffect(() => {
  document.documentElement.lang = locale.value === 'zh' ? 'zh-CN' : 'en'
  document.documentElement.dataset.theme = isDark.value ? 'dark' : 'light'
  document
    .querySelector('meta[name="theme-color"]')
    ?.setAttribute('content', isDark.value ? '#0a0a0a' : '#fafaf8')
})

// The route is the only source of the document title.
watch(
  () => route.fullPath,
  () => {
    const key = (route.meta.titleKey as string | undefined) ?? 'nav.home'
    // Compare the key, not the translated string: `t('nav.home')` is 首页 in zh,
    // so matching on 'Home' silently fell back to the section form there.
    document.title = key === 'nav.home' ? `pir — ${t('site.tagline')}` : `${t(key)} · pir`
  },
  { immediate: true },
)

const themeOverrides = computed<GlobalThemeOverrides>(() => ({
  common: {
    primaryColor: '#a78bfa',
    primaryColorHover: '#bda4fc',
    primaryColorPressed: '#8b5cf6',
    primaryColorSuppl: '#a78bfa',
    borderRadius: '10px',
    fontFamily:
      "'Inter var', ui-sans-serif, system-ui, -apple-system, 'Segoe UI', Roboto, 'Noto Sans SC', sans-serif",
    fontFamilyMono:
      "ui-monospace, 'SF Mono', 'Cascadia Code', 'JetBrains Mono', Menlo, Consolas, monospace",
  },
  Card: {
    borderRadius: '14px',
  },
  Code: {
    borderRadius: '10px',
  },
}))
</script>

<template>
  <NConfigProvider
    :theme="isDark ? darkTheme : null"
    :theme-overrides="themeOverrides"
    :locale="locale === 'zh' ? zhCN : enUS"
    :date-locale="locale === 'zh' ? dateZhCN : dateEnUS"
  >
    <NMessageProvider>
      <NDialogProvider>
        <a
          href="#main"
          class="sr-only focus:not-sr-only focus:fixed focus:left-4 focus:top-4 focus:z-[100] focus:rounded-lg focus:bg-[var(--card)] focus:px-4 focus:py-2"
        >
          {{ t('nav.skipToContent') }}
        </a>
        <div class="flex min-h-screen flex-col">
          <ScrollProgress />
          <SiteHeader v-model:dark="isDark" />
          <main id="main" class="flex-1">
            <RouterView v-slot="{ Component }">
              <Transition v-if="useTransition" :name="transitionName" mode="out-in">
                <component :is="Component" :key="routeKey" />
              </Transition>
              <component :is="Component" v-else :key="routeKey" />
            </RouterView>
          </main>
          <SiteFooter />
        </div>
      </NDialogProvider>
    </NMessageProvider>
  </NConfigProvider>
</template>
