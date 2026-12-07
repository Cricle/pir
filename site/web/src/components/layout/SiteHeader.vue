<script setup lang="ts">
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { useRoute, useRouter } from 'vue-router'
import { useStorage, useWindowScroll } from '@vueuse/core'
import {
  NButton,
  NButtonGroup,
  NDrawer,
  NDrawerContent,
  NIcon,
  NTooltip,
} from 'naive-ui'
import { MenuOutline, MoonOutline, SunnyOutline } from '@vicons/ionicons5'
import { localeLabels, LOCALES, type Locale } from '@/i18n'
import { localizedPath, stripLocale } from '@/i18n/paths'
import { rememberLocale } from '@/router'

const props = defineProps<{ dark: boolean }>()
const emit = defineEmits<{ 'update:dark': [value: boolean] }>()

const { t, locale } = useI18n()
const router = useRouter()
const route = useRoute()
const { y } = useWindowScroll()

const open = useStorage('pir-site-nav-open', false)

const links = [
  { to: '/features', key: 'nav.features' },
  { to: '/docs', key: 'nav.docs' },
  { to: '/cli', key: 'nav.cli' },
  { to: '/sdk', key: 'nav.sdk' },
] as const

const lang = computed<Locale>(() => (locale.value === 'zh' ? 'zh' : 'en'))

/**
 * Links carry the language prefix themselves. The router would fill it in from
 * the remembered choice, but an href that lies about its destination breaks
 * middle-click and "copy link address".
 */
const localized = computed(() =>
  links.map((link) => ({ key: link.key, to: localizedPath(link.to, lang.value) })),
)

const homePath = computed(() => localizedPath('/', lang.value))

const scrolled = computed(() => y.value > 8)

/** Switching language is a navigation: same page, other tree. */
function switchLocale(next: Locale): void {
  if (lang.value === next) return
  // Persist first: the route guard resolves unprefixed paths from this memory.
  rememberLocale(next)
  void router.push({
    path: localizedPath(stripLocale(route.path), next),
    query: route.query,
    hash: route.hash,
  })
}

function go(to: string): void {
  open.value = false
  void router.push(to)
}
</script>

<template>
  <header
    class="sticky top-0 z-50 border-b backdrop-blur-xl transition-colors duration-200"
    :class="scrolled ? 'border-[var(--line)] bg-[var(--page)]/85' : 'border-transparent bg-transparent'"
    style="padding-top: env(safe-area-inset-top)"
  >
    <div class="shell flex h-16 items-center gap-4">
      <RouterLink :to="homePath" class="flex items-center gap-2.5" @click="open = false">
        <svg viewBox="0 0 32 32" class="size-7 shrink-0" aria-hidden="true">
          <rect width="32" height="32" rx="7" fill="currentColor" opacity="0.08" />
          <path
            d="M11.6 9.5h6.7c3.7 0 6.2 2.4 6.2 5.9s-2.5 5.9-6.2 5.9h-3.5v4.6h-3.2V9.5zm3.2 3.2v5.4h3.3c2 0 3.2-1.1 3.2-2.7s-1.2-2.7-3.2-2.7h-3.3z"
            fill="currentColor"
          />
        </svg>
        <span class="flex items-baseline gap-2">
          <span class="font-mono text-[0.95rem] font-semibold tracking-tight">pir</span>
          <span class="hidden text-xs text-[var(--text-dim)] sm:inline">{{ t('site.tagline') }}</span>
        </span>
      </RouterLink>

      <nav class="ml-2 hidden items-center gap-1 md:flex" aria-label="Main">
        <RouterLink
          v-for="link in localized"
          :key="link.to"
          :to="link.to"
          class="rounded-lg px-3 py-2 text-sm text-[var(--text-muted)] transition-colors hover:bg-[var(--card)] hover:text-[var(--text)]"
          active-class="text-[var(--text)] bg-[var(--card)]"
        >
          {{ t(link.key) }}
        </RouterLink>
      </nav>

      <div class="ml-auto flex items-center gap-2">
        <NButtonGroup size="small" class="hidden sm:flex">
          <NButton
            v-for="item in LOCALES"
            :key="item"
            :type="locale === item ? 'primary' : 'default'"
            :quaternary="locale !== item"
            class="min-h-9"
            @click="switchLocale(item)"
          >
            {{ localeLabels[item] }}
          </NButton>
        </NButtonGroup>

        <NTooltip>
          <template #trigger>
            <NButton
              quaternary
              circle
              class="size-11"
              :aria-label="t('theme.toggle')"
              @click="emit('update:dark', !props.dark)"
            >
              <template #icon>
                <NIcon :component="props.dark ? SunnyOutline : MoonOutline" />
              </template>
            </NButton>
          </template>
          {{ t('theme.toggle') }}
        </NTooltip>

        <NButton
          quaternary
          circle
          class="size-11 md:hidden"
          :aria-label="t('nav.openMenu')"
          @click="open = true"
        >
          <template #icon>
            <NIcon :component="MenuOutline" />
          </template>
        </NButton>
      </div>
    </div>

    <NDrawer v-model:show="open" placement="right" :width="300">
      <NDrawerContent :title="t('nav.menu')" closable>
        <div class="flex flex-col gap-1">
          <NButton
            v-for="link in [{ to: homePath, key: 'nav.home' }, ...localized]"
            :key="link.to"
            quaternary
            size="large"
            class="!justify-start"
            @click="go(link.to)"
          >
            {{ t(link.key) }}
          </NButton>
        </div>
        <template #footer>
          <div class="flex w-full items-center justify-between gap-2">
            <NButtonGroup size="small">
              <NButton
                v-for="item in LOCALES"
                :key="item"
                :type="locale === item ? 'primary' : 'default'"
                @click="switchLocale(item)"
              >
                {{ localeLabels[item] }}
              </NButton>
            </NButtonGroup>
            <NButton size="small" @click="emit('update:dark', !props.dark)">
              {{ props.dark ? t('theme.light') : t('theme.dark') }}
            </NButton>
          </div>
        </template>
      </NDrawerContent>
    </NDrawer>
  </header>
</template>
