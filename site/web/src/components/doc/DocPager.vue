<script setup lang="ts">
import { useI18n } from 'vue-i18n'
import { NIcon } from 'naive-ui'
import { ArrowBackOutline, ArrowForwardOutline } from '@vicons/ionicons5'
import type { DocNeighbour } from '@/types/doc'

defineProps<{ prev: DocNeighbour | null; next: DocNeighbour | null }>()
const { t } = useI18n()
</script>

<template>
  <nav class="mt-14 grid gap-3 border-t border-[var(--line)] pt-6 sm:grid-cols-2">
    <LocalLink
      v-if="prev"
      :to="`/docs/${prev.slug}`"
      class="card group flex min-h-16 flex-col justify-center gap-1 px-4 py-3"
    >
      <span class="flex items-center gap-1.5 text-[0.7rem] uppercase tracking-wider text-[var(--text-dim)]">
        <NIcon :component="ArrowBackOutline" /> {{ t('actions.previous') }}
      </span>
      <span class="text-sm font-medium text-[var(--text)]">{{ prev.title }}</span>
    </LocalLink>
    <span v-else />

    <LocalLink
      v-if="next"
      :to="`/docs/${next.slug}`"
      class="card group flex min-h-16 flex-col justify-center gap-1 px-4 py-3 sm:items-end sm:text-right"
    >
      <span class="flex items-center gap-1.5 text-[0.7rem] uppercase tracking-wider text-[var(--text-dim)]">
        {{ t('actions.next') }} <NIcon :component="ArrowForwardOutline" />
      </span>
      <span class="text-sm font-medium text-[var(--text)]">{{ next.title }}</span>
    </LocalLink>
  </nav>
</template>
