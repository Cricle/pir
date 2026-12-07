<script setup lang="ts">
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { charts } from '@/data/compare'
import { useLocalized } from '@/i18n/useLocalized'
import { useReveal } from '@/composables/useReveal'

/**
 * Two charts, not five.
 *
 * The full measurement set lives in `docs/sdk.md` and
 * `docs/archive/0.3.4-plan.md`.
 * What belongs on the landing page is only what changes a decision: what a run
 * costs (why the lane choice matters) and what the binary costs to ship. The
 * per-request payload, the 1,000-round memory soak and the session-listing
 * before/after were accurate and were also three more paragraphs of small
 * print for a reader who had not yet decided to install anything.
 */
const { t } = useI18n()
const localize = useLocalized()
const { revealed } = useReveal('perf')

const shown = computed(() => charts.filter((chart) => chart.id === 'lanes' || chart.id === 'binary'))

const scaled = computed(() =>
  shown.value.map((chart) => {
    const max = Math.max(...chart.bars.map((bar) => bar.value))
    return {
      ...chart,
      bars: chart.bars.map((bar) => ({
        ...bar,
        ratio: max === 0 ? 0 : Math.max(bar.value / max, 0.012),
      })),
    }
  }),
)
</script>

<template>
  <section id="performance" class="shell scroll-mt-24 py-14 sm:py-20">
    <div class="mb-8 max-w-2xl">
      <p class="eyebrow">{{ t('home.perfEyebrow') }}</p>
      <h2
        class="mt-3 text-balance font-semibold leading-tight tracking-[-0.02em]"
        style="font-size: clamp(1.3rem, 2.2vw, 1.8rem)"
      >
        {{ t('home.perfTitle') }}
      </h2>
      <p class="mt-3 text-pretty text-sm leading-relaxed text-[var(--text-muted)]">
        {{ t('home.perfLead') }}
      </p>
    </div>

    <div
      data-reveal="perf"
      class="grid gap-4 lg:grid-cols-2 reveal-stagger"
      :class="{ 'is-in': revealed }"
    >
      <figure
        v-for="(chart, index) in scaled"
        :key="chart.id"
        class="card flex flex-col p-5"
        :style="{ '--i': index }"
      >
        <figcaption>
          <h3 class="text-sm font-semibold tracking-tight text-[var(--text)]">
            {{ localize(chart.title) }}
          </h3>
          <p class="mt-1.5 text-[0.78rem] leading-relaxed text-[var(--text-dim)]">
            {{ localize(chart.caption) }}
          </p>
        </figcaption>

        <table class="mt-5 w-full border-collapse">
          <caption class="sr-only">{{ localize(chart.title) }}</caption>
          <tbody>
            <tr v-for="bar in chart.bars" :key="bar.label.en">
              <th scope="row" class="w-[42%] py-1.5 pr-3 text-left align-middle font-normal">
                <span class="text-[0.76rem] leading-snug text-[var(--text-muted)]">
                  {{ localize(bar.label) }}
                </span>
              </th>
              <td class="py-1.5 align-middle">
                <span class="flex items-center gap-2.5">
                  <span class="h-2 flex-1 overflow-hidden rounded-full bg-[var(--card-hover)]">
                    <span
                      data-bar
                      class="block h-full rounded-full"
                      :class="bar.emphasis ? 'bg-[var(--color-accent)]' : 'bg-[var(--color-accent)]/40'"
                      :style="{ transform: `scaleX(${revealed ? bar.ratio : 0})` }"
                    />
                  </span>
                  <span
                    class="w-[5.5rem] shrink-0 text-right font-mono text-[0.74rem] tabular-nums"
                    :class="bar.emphasis ? 'text-[var(--text)]' : 'text-[var(--text-dim)]'"
                  >
                    {{ bar.display }}
                  </span>
                </span>
              </td>
            </tr>
          </tbody>
        </table>

        <p class="mt-auto pt-4 font-mono text-[0.66rem] leading-relaxed text-[var(--text-dim)]">
          {{ chart.source }}
        </p>
      </figure>
    </div>
  </section>
</template>
