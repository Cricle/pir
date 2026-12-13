<script setup lang="ts">
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { useReveal } from '@/composables/useReveal'
import LocalLink from '@/components/ui/LocalLink.vue'

/**
 * The landing page's way into the handbook, grouped by what the reader is
 * about to do rather than by how the markdown index happens to be ordered.
 *
 * The mirror of this list is `docs/README.md`: the site build parses that file
 * for its navigation, so the index is the source of truth for what exists and
 * these six rows are the same layers in the same order. Each row names every
 * page of its layer, because a partial list is a second index that can disagree
 * with the first — `scripts/check_site.py` prints what the sidebar derives
 * from the markdown, which is what this must match.
 */
const { t } = useI18n()
const { revealed } = useReveal('docs-layers')

interface Layer {
  key: string
  slugs: string[]
  accent?: 'new'
}

const layers: Layer[] = [
  { key: 'install', slugs: ['getting-started', 'cli', 'tui'] },
  { key: 'sessions', slugs: ['sessions-and-jobs', 'foreman'] },
  { key: 'configure', slugs: ['settings', 'environment-variables', 'providers'] },
  { key: 'extend', slugs: ['extensions', 'hooks', 'mcp', 'customization', 'builtins'] },
  { key: 'embed', slugs: ['sdk', 'architecture', 'crate-extraction', 'durable-spec'] },
  { key: 'phone', slugs: ['phone', 'remote'], accent: 'new' },
  { key: 'evidence', slugs: ['field-verification'] },
]

const rows = computed(() =>
  layers.map((layer) => ({
    ...layer,
    label: t(`home.docsLayer_${layer.key}`),
    note: t(`home.docsLayer_${layer.key}Note`),
  })),
)
</script>

<template>
  <section id="docs-entry" class="shell scroll-mt-24 py-12 sm:py-16">
    <div class="mb-7 flex flex-col gap-2 sm:flex-row sm:items-end sm:justify-between">
      <div class="max-w-xl">
        <p class="eyebrow">{{ t('home.docsEyebrow') }}</p>
        <h2
          class="mt-2 text-balance font-semibold leading-tight tracking-[-0.025em]"
          style="font-size: clamp(1.5rem, 2.6vw, 2.05rem)"
        >
          {{ t('home.docsTitle') }}
        </h2>
        <p class="mt-2.5 text-pretty text-[0.9rem] leading-relaxed text-[var(--text-muted)]">
          {{ t('home.docsLead') }}
        </p>
      </div>
      <LocalLink
        to="/docs"
        class="inline-flex min-h-9 shrink-0 items-center text-[0.82rem] text-[var(--color-accent)] hover:underline"
      >
        {{ t('home.docsEnter') }} →
      </LocalLink>
    </div>

    <div data-reveal="docs-layers" class="reveal" :class="{ 'is-in': revealed }">
      <ol class="grid gap-2">
        <li
          v-for="(row, index) in rows"
          :key="row.key"
          class="grid grid-cols-[1.5rem_1fr] items-start gap-3 rounded-xl border border-[var(--line)] bg-[var(--card)] px-4 py-3.5 transition-colors hover:border-[var(--color-accent)]/40 sm:grid-cols-[1.5rem_11rem_1fr_auto]"
          :style="{ transitionDelay: `${index * 50}ms` }"
        >
          <span class="mt-0.5 font-mono text-[0.7rem] tabular-nums text-[var(--text-dim)]">
            {{ index + 1 }}
          </span>
          <span class="flex flex-wrap items-baseline gap-1.5 text-[0.86rem] font-medium text-[var(--text)]">
            {{ row.label }}
            <span
              v-if="row.accent === 'new'"
              class="rounded px-1 py-0.5 font-mono text-[0.52rem] uppercase tracking-[0.06em] text-[var(--color-accent)] ring-1 ring-[var(--color-accent)]/40"
            >
              {{ t('home.docsPhoneNew') }}
            </span>
          </span>
          <span class="col-start-2 text-[0.76rem] leading-relaxed text-[var(--text-dim)] sm:col-start-3">
            {{ row.note }}
          </span>
          <span class="col-start-2 flex flex-wrap gap-x-3 gap-y-1 sm:col-start-4 sm:justify-end">
            <LocalLink
              v-for="slug in row.slugs"
              :key="slug"
              :to="`/docs/${slug}`"
              class="font-mono text-[0.68rem] text-[var(--text-muted)] transition-colors hover:text-[var(--color-accent)]"
            >
              {{ slug }}
            </LocalLink>
          </span>
        </li>
      </ol>
    </div>
  </section>
</template>