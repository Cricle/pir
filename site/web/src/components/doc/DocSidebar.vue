<script setup lang="ts">
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { NSelect } from 'naive-ui'
import type { DocMeta } from '@/types/doc'
import { groupLabel } from '@/types/doc'

/** Left column on desktop; a compact select on phones. */
const props = defineProps<{ docs: DocMeta[]; current: string }>()

const { t, locale } = useI18n()

const groups = computed(() => {
  const order: string[] = []
  const buckets = new Map<string, DocMeta[]>()
  for (const doc of props.docs) {
    if (!buckets.has(doc.group)) {
      buckets.set(doc.group, [])
      order.push(doc.group)
    }
    buckets.get(doc.group)?.push(doc)
  }
  return order.map((group) => ({ group, docs: buckets.get(group) ?? [] }))
})

const options = computed(() =>
  groups.value.map((entry) => ({
    type: 'group' as const,
    label: groupLabel(entry.group, String(locale)),
    key: entry.group,
    children: entry.docs.map((doc) => ({ label: doc.title, value: doc.slug })),
  })),
)
</script>

<template>
  <nav :aria-label="t('actions.docsNav')">
    <!-- Phones and small tablets get a select: a 40-item sidebar would eat the
         whole viewport. -->
    <div class="lg:hidden">
      <NSelect
        :value="current"
        :options="options"
        filterable
        :placeholder="t('actions.docsNav')"
        @update:value="(slug: string) => $router.push(`/docs/${slug}`)"
      />
    </div>

    <div class="hidden lg:block">
      <p class="eyebrow mb-3">{{ t('actions.docsNav') }}</p>
      <div class="space-y-5">
        <div v-for="entry in groups" :key="entry.group">
          <p class="mb-1.5 text-[0.7rem] font-semibold uppercase tracking-[0.1em] text-[var(--text-dim)]">
            {{ groupLabel(entry.group, locale) }}
          </p>
          <ul class="space-y-0.5 border-l border-[var(--line)]">
            <li v-for="doc in entry.docs" :key="doc.slug">
              <LocalLink
                :to="`/docs/${doc.slug}`"
                class="-ml-px block border-l py-1.5 pl-3 text-[0.82rem] leading-snug transition-all duration-150"
                :class="
                  doc.slug === current
                    ? 'border-[var(--color-accent)] text-[var(--text)]'
                    : 'border-transparent text-[var(--text-muted)] hover:border-[var(--line-strong)] hover:text-[var(--text)]'
                "
              >
                {{ doc.title }}
              </LocalLink>
            </li>
          </ul>
        </div>
      </div>
    </div>
  </nav>
</template>
