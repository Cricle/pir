<script setup lang="ts">
import { computed } from 'vue'
import { perfCompare } from '@/data/compare'
import { useLocalized } from '@/i18n/useLocalized'
import { useReveal } from '@/composables/useReveal'
import LocalLink from '@/components/ui/LocalLink.vue'

/**
 * The one measured "faster" claim on the landing page.
 *
 * It is scoped to process overhead — spawn, parse the session, build the first
 * request — because that is where the native runtime shows up consistently.
 * Task cost is a different measurement and does not favour pir overall, so the
 * scope note below the cards says so rather than letting the two blur.
 */
const localize = useLocalized()
const { revealed } = useReveal('perf-compare')

const max = computed(() => Math.max(...perfCompare.rows.flatMap((row) => [row.pi, row.pir])))
const ratio = (value: number) => Math.max(value / max.value, 0.012)
</script>

<template>
  <section id="performance" class="shell scroll-mt-24 py-12 sm:py-16">
    <div class="grid gap-8 lg:grid-cols-[1fr_1.25fr] lg:items-start">
      <header class="max-w-xl">
        <p class="eyebrow">{{ localize(perfCompare.eyebrow) }}</p>
        <h2
          class="mt-3 text-balance font-semibold leading-tight tracking-[-0.025em]"
          style="font-size: clamp(1.55rem, 2.8vw, 2.15rem)"
        >
          {{ localize(perfCompare.title) }}
        </h2>
        <p class="mt-3 text-pretty text-[0.92rem] leading-relaxed text-[var(--text-muted)]">
          {{ localize(perfCompare.lead) }}
        </p>
        <LocalLink
          to="/features#ab"
          class="mt-5 inline-flex min-h-9 items-center text-[0.82rem] text-[var(--color-accent)] hover:underline"
        >
          {{ localize(perfCompare.cta) }} →
        </LocalLink>
      </header>

      <figure
        data-reveal="perf-compare"
        class="card overflow-hidden rounded-2xl border border-[var(--line)] border-t-2 border-t-[var(--color-accent)]/50 bg-[var(--card)] p-4 reveal sm:p-5"
        :class="{ 'is-in': revealed }"
      >
        <figcaption class="flex flex-wrap items-baseline justify-between gap-x-4 gap-y-2">
          <span class="font-mono text-[0.62rem] uppercase tracking-[0.08em] text-[var(--text-dim)]">
            {{ localize(perfCompare.axis) }}
          </span>
          <span class="flex items-center gap-4 font-mono text-[0.62rem] text-[var(--text-dim)]">
            <span class="flex items-center gap-1.5">
              <span class="size-1.5 rounded-full bg-[var(--text-dim)]/50" aria-hidden="true"></span>
              {{ localize(perfCompare.piLabel) }}
            </span>
            <span class="flex items-center gap-1.5 text-[var(--text-muted)]">
              <span class="size-1.5 rounded-full bg-[var(--color-accent)]" aria-hidden="true"></span>
              {{ localize(perfCompare.pirLabel) }}
            </span>
          </span>
        </figcaption>

        <div class="mt-5 space-y-3.5">
          <div
            v-for="row in perfCompare.rows"
            :key="row.size.en"
            class="grid grid-cols-[3.2rem_1fr] items-center gap-3"
          >
            <span class="font-mono text-[0.68rem] tabular-nums text-[var(--text-dim)]">
              {{ localize(row.size) }}
            </span>
            <div class="space-y-1">
              <div class="flex items-center gap-2">
                <span class="h-1.5 flex-1 overflow-hidden rounded-full bg-[var(--card-hover)]">
                  <span
                    class="block h-full origin-left rounded-full bg-[var(--text-dim)]/45 transition-transform duration-700 ease-out"
                    :style="{ transform: `scaleX(${revealed ? ratio(row.pi) : 0})` }"
                  />
                </span>
                <span class="w-12 shrink-0 text-right font-mono text-[0.66rem] tabular-nums text-[var(--text-dim)]">
                  {{ row.pi }} ms
                </span>
              </div>
              <div class="flex items-center gap-2">
                <span class="h-1.5 flex-1 overflow-hidden rounded-full bg-[var(--card-hover)]">
                  <span
                    class="block h-full origin-left rounded-full bg-[var(--color-accent)] transition-transform duration-700 ease-out"
                    :style="{ transform: `scaleX(${revealed ? ratio(row.pir) : 0})` }"
                  />
                </span>
                <span class="w-12 shrink-0 text-right font-mono text-[0.66rem] tabular-nums text-[var(--text)]">
                  {{ row.pir }} ms
                </span>
              </div>
            </div>
          </div>
        </div>

        <p class="mt-4 border-t border-[var(--line)] pt-3 font-mono text-[0.62rem] leading-relaxed text-[var(--text-dim)]">
          {{ perfCompare.source }}
        </p>
      </figure>
    </div>

    <dl class="mt-4 grid gap-3 sm:grid-cols-3">
      <div
        v-for="stat in perfCompare.stats"
        :key="stat.value"
        class="card border-l-2 border-l-[var(--color-accent)]/60 px-4 py-3.5"
      >
        <dt class="text-3xl font-semibold leading-none tabular-nums text-[var(--color-accent)] sm:text-4xl">
          {{ stat.value }}
        </dt>
        <dd class="mt-1.5 text-[0.72rem] leading-snug text-[var(--text-muted)]">
          {{ localize(stat.label) }}
        </dd>
      </div>
    </dl>

    <p class="mt-3 max-w-3xl text-[0.72rem] leading-relaxed text-[var(--text-dim)]">
      {{ localize(perfCompare.scope) }}
    </p>
  </section>
</template>
