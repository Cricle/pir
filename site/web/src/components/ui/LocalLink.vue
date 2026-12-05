<script setup lang="ts">
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { RouterLink } from 'vue-router'
import { localizedPath } from '@/i18n/paths'
import type { RouteLocationRaw } from 'vue-router'

/**
 * `RouterLink` that carries the current language prefix.
 *
 * Registered globally as `<LocalLink>`, so a page written with
 * `<LocalLink to="/docs/cli">` produces `/docs/cli` in English and
 * `/zh/docs/cli` in Chinese — the href in the DOM is the real destination,
 * which keeps middle-click and "copy link address" honest.
 */
const props = defineProps<{ to: RouteLocationRaw }>()

const { locale } = useI18n()

const resolved = computed<RouteLocationRaw>(() => {
  if (typeof props.to !== 'string') return props.to
  return localizedPath(props.to, locale.value === 'zh' ? 'zh' : 'en')
})
</script>

<template>
  <RouterLink v-bind="$attrs" :to="resolved">
    <slot />
  </RouterLink>
</template>
