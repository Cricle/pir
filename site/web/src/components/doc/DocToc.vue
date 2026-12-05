<script setup lang="ts">
import { useI18n } from 'vue-i18n'
import type { TocEntry } from '@/types/doc'
import { useScrollSpy, useSmoothScroll } from '@/composables/useDocs'

const props = defineProps<{ entries: TocEntry[] }>()
const { t } = useI18n()

const { active } = useScrollSpy(() => props.entries)
const scrollTo = useSmoothScroll()
</script>

<template>
  <aside v-if="entries.length > 1" class="hidden xl:block">
    <div class="sticky top-24">
      <p class="eyebrow mb-3">{{ t('actions.onThisPage') }}</p>
      <ul class="space-y-0.5 border-l border-[var(--line)]">
        <li v-for="entry in entries" :key="entry.id">
          <button
            type="button"
            class="-ml-px block w-full border-l py-1.5 pl-3 text-left text-[0.78rem] leading-snug transition-colors"
            :class="[
              entry.level === 3 ? 'pl-6' : '',
              active === entry.id
                ? 'border-[var(--color-accent)] text-[var(--text)]'
                : 'border-transparent text-[var(--text-dim)] hover:text-[var(--text-muted)]',
            ]"
            @click="scrollTo(entry.id)"
          >
            {{ entry.text }}
          </button>
        </li>
      </ul>
    </div>
  </aside>
</template>
