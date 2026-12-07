<script setup lang="ts">
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { compareRows } from '@/data/compare'
import { useLocalized } from '@/i18n/useLocalized'
import { useReveal } from '@/composables/useReveal'
import { fillSiteFacts, useSiteInfo } from '@/composables/useSiteInfo'

/**
 * Upstream vs pir — as a matrix that can be scanned, not read.
 *
 * The previous version was a ten-row, two-column table of full sentences. It
 * was accurate and it was unscannable: every cell was a paragraph, so finding
 * "what is actually different" meant reading all twenty cells.
 *
 * Two changes fix that. Rows are grouped by whether upstream has the surface
 * at all (`absent`) versus merely doing it differently (`differs`), and every
 * cell is now a short noun phrase. The rows where both sides agree moved out
 * of the table into one line underneath — they are the premise of the
 * comparison, not a finding.
 */
const { t } = useI18n()
const localize = useLocalized()
const site = useSiteInfo()

/** Fill `{protocol}` and the other live repository facts at render time. */
const text = (value: { en: string; zh: string }): string =>
  fillSiteFacts(localize(value), site.value)
const { revealed: headIn } = useReveal('compare-head')
const { revealed: tableIn } = useReveal('compare-table')

const absent = computed(() => compareRows.filter((row) => row.upstream === null))
const differs = computed(() => compareRows.filter((row) => row.upstream !== null))
</script>

<template>
  <section id="compare" class="shell scroll-mt-24 py-16 sm:py-20">
    <div data-reveal="compare-head" class="mb-8 max-w-2xl reveal" :class="{ 'is-in': headIn }">
      <p class="eyebrow">{{ t('home.compareEyebrow') }}</p>
      <h2
        class="mt-3 text-balance font-semibold leading-tight tracking-[-0.02em]"
        style="font-size: clamp(1.3rem, 2.2vw, 1.8rem)"
      >
        {{ t('home.compareTitle') }}
      </h2>
      <p class="mt-3 text-pretty text-sm leading-relaxed text-[var(--text-muted)]">
        {{ t('home.compareLead') }}
      </p>
    </div>

    <!-- The headline finding first: surfaces that have no upstream counterpart
         at all. A three-column grid rather than a table row, because these are
         the loudest claim on the page. -->
    <div
      data-reveal="compare-table"
      class="reveal"
      :class="{ 'is-in': tableIn }"
    >
      <p class="mb-3 font-mono text-[0.68rem] uppercase tracking-[0.09em] text-[var(--text-dim)]">
        {{ t('home.compareAbsentGroup') }}
      </p>
      <!-- Column count follows the row count: two absent surfaces would leave a
           hole in a fixed three-column grid. -->
      <ul class="grid gap-3" :class="absent.length >= 3 ? 'md:grid-cols-3' : 'md:grid-cols-2'">
        <li
          v-for="row in absent"
          :key="row.dimension.en"
          class="card border-[var(--color-accent)]/25 p-4"
        >
          <p class="text-[0.82rem] font-semibold text-[var(--text)]">
            {{ text(row.dimension) }}
          </p>
          <p class="mt-1.5 text-[0.78rem] leading-relaxed text-[var(--text-muted)]">
            {{ text(row.pir) }}
          </p>
          <p class="mt-2 font-mono text-[0.66rem] uppercase tracking-[0.08em] text-[var(--color-accent)]">
            {{ t('home.compareAbsent') }}
          </p>
        </li>
      </ul>

      <p class="mb-3 mt-9 font-mono text-[0.68rem] uppercase tracking-[0.09em] text-[var(--text-dim)]">
        {{ t('home.compareDiffersGroup') }}
      </p>
      <div class="scroll-x rounded-xl border border-[var(--line)]">
        <table class="w-full min-w-[38rem] text-left text-sm">
          <thead>
            <tr
              class="border-b border-[var(--line)] text-[0.68rem] uppercase tracking-[0.08em] text-[var(--text-dim)]"
            >
              <th class="w-[22%] px-4 py-2.5 font-medium">{{ t('home.compareDimension') }}</th>
              <th class="w-[35%] px-4 py-2.5 font-medium">
                {{ t('home.compareUpstream') }}
                <code class="ml-1 font-mono text-[0.95em] normal-case text-[var(--text-dim)]">pi</code>
              </th>
              <th class="px-4 py-2.5 font-medium">
                {{ t('home.compareOurs') }}
                <code class="ml-1 font-mono text-[0.95em] normal-case text-[var(--color-accent)]">pir</code>
              </th>
            </tr>
          </thead>
          <tbody>
            <tr
              v-for="row in differs"
              :key="row.dimension.en"
              class="border-b border-[var(--line)] last:border-0"
            >
              <td class="px-4 py-2.5 text-[0.8rem] font-medium text-[var(--text)]">
                {{ text(row.dimension) }}
              </td>
              <td class="px-4 py-2.5 text-[0.8rem] leading-snug text-[var(--text-dim)]">
                {{ text(row.upstream!) }}
              </td>
              <td class="px-4 py-2.5 text-[0.8rem] leading-snug text-[var(--text-muted)]">
                {{ text(row.pir) }}
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>

    <div class="mt-4 grid gap-2 sm:grid-cols-2">
      <p class="rounded-lg border border-[var(--line)] px-3.5 py-2.5 text-[0.74rem] leading-relaxed text-[var(--text-dim)]">
        <span class="font-medium text-[var(--text-muted)]">{{ t('home.compareSameLabel') }}</span>
        {{ t('home.compareSame') }}
      </p>
      <details class="rounded-lg border border-[var(--line)] px-3.5 py-2.5">
        <summary
          class="cursor-pointer select-none text-[0.74rem] text-[var(--text-muted)] hover:text-[var(--text)]"
        >
          {{ t('home.compareSource') }}
        </summary>
        <p class="mt-2 text-[0.72rem] leading-relaxed text-[var(--text-dim)]">
          {{ t('home.compareNote') }}
        </p>
      </details>
    </div>
  </section>
</template>
