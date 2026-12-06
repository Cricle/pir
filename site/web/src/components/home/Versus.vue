<script setup lang="ts">
import { useI18n } from 'vue-i18n'
import { ecosystem, versusCopy, versusRows, versusStats } from '@/data/compare'
import { useLocalized } from '@/i18n/useLocalized'
import { useReveal } from '@/composables/useReveal'
import LocalLink from '@/components/ui/LocalLink.vue'

/**
 * The landing-page comparison, as a split panel rather than a table.
 *
 * The full matrix is on Features. This is six rows and three numbers: enough
 * for a reader to see the shape of the difference in one glance, and short
 * enough that it never becomes the manual the old eight-row table was.
 */
const { t } = useI18n()
const localize = useLocalized()
const { revealed } = useReveal('versus')
</script>

<template>
  <section id="versus" class="shell scroll-mt-24 py-12 sm:py-16">
    <div class="grid gap-8 lg:grid-cols-[1.02fr_1.55fr] lg:items-start">
      <header class="max-w-xl">
        <p class="eyebrow">{{ localize(versusCopy.eyebrow) }}</p>
        <h2
          class="mt-3 text-balance font-semibold leading-tight tracking-[-0.025em]"
          style="font-size: clamp(1.55rem, 2.8vw, 2.15rem)"
        >
          {{ localize(versusCopy.title) }}
        </h2>
        <p class="mt-3 text-pretty text-[0.92rem] leading-relaxed text-[var(--text-muted)]">
          {{ localize(versusCopy.lead) }}
        </p>
        <LocalLink
          to="/features#compare"
          class="mt-5 inline-flex min-h-9 items-center text-[0.82rem] text-[var(--color-accent)] hover:underline"
        >
          {{ localize(versusCopy.cta) }} →
        </LocalLink>
      </header>

      <div
        data-reveal="versus"
        class="overflow-hidden rounded-2xl border border-[var(--line)] border-t-2 border-t-[var(--color-accent)]/50 bg-[var(--card)] reveal"
        :class="{ 'is-in': revealed }"
      >
        <div
          class="grid grid-cols-[5.5rem_1fr_1fr] gap-3 border-b border-[var(--line)] bg-[var(--code-bg)] px-4 py-2.5 font-mono text-[0.62rem] uppercase tracking-[0.08em]"
        >
          <span aria-hidden="true"></span>
          <span class="flex items-baseline gap-1.5 text-[var(--text-dim)]">
            <span class="font-mono text-[0.95rem] font-semibold normal-case tracking-normal">pi</span>
            <span class="text-[0.58rem]">upstream</span>
          </span>
          <span class="flex items-baseline gap-1.5 text-[var(--color-accent)]">
            <span class="font-mono text-[0.95rem] font-semibold normal-case tracking-normal">pir</span>
            <span class="text-[0.58rem]">native</span>
          </span>
        </div>

        <div
          v-for="row in versusRows"
          :key="row.dimension.en"
          class="grid grid-cols-[5.5rem_1fr_1fr] gap-3 border-b border-[var(--line)] px-4 py-3 last:border-0"
        >
          <p class="text-[0.7rem] font-medium leading-snug text-[var(--text-dim)]">
            {{ localize(row.dimension) }}
          </p>
          <p class="text-[0.76rem] leading-snug text-[var(--text-dim)]">
            {{ localize(row.upstream) }}
            <span
              v-if="row.absent"
              class="mt-0.5 block font-mono text-[0.54rem] uppercase tracking-[0.06em] text-[var(--color-accent)]/70"
            >
              {{ localize(versusCopy.absent) }}
            </span>
          </p>
          <p class="flex gap-1.5 text-[0.76rem] leading-snug text-[var(--text)]">
            <span
              class="mt-[0.38rem] size-1.5 shrink-0 rounded-full"
              :class="row.absent ? 'bg-[var(--color-accent)]' : 'bg-[var(--text-dim)]'"
              aria-hidden="true"
            ></span>
            <span>{{ localize(row.pir) }}</span>
          </p>
        </div>
      </div>
    </div>

    <dl class="mt-4 grid gap-3 sm:grid-cols-3">
      <div
        v-for="stat in versusStats"
        :key="stat.value"
        class="card flex items-baseline gap-3 border-l-2 px-4 py-3.5"
        :class="stat.value === '3' ? 'border-l-[var(--color-warning)]/60' : 'border-l-[var(--color-accent)]/60'"
      >
        <dt
          class="text-4xl font-semibold leading-none tabular-nums sm:text-5xl"
          :class="stat.value === '3' ? 'text-[var(--color-warning)]' : 'text-[var(--color-accent)]'"
        >
          {{ stat.value }}
        </dt>
        <dd class="text-[0.74rem] leading-snug text-[var(--text-muted)]">
          {{ localize(stat.label) }}
        </dd>
      </div>
    </dl>

    <p class="mt-3 text-[0.72rem] leading-relaxed text-[var(--text-dim)]">
      {{ localize(versusCopy.costNote) }}
    </p>

    <p class="mt-2 text-[0.72rem] leading-relaxed text-[var(--text-dim)]">
      {{ t('home.compareSame') }}
    </p>

    <div
      class="mt-8 rounded-2xl border border-[var(--line)] border-t-2 border-t-[var(--color-accent)]/40 bg-[var(--card)] p-5 sm:p-6"
    >
      <div class="flex flex-wrap items-start justify-between gap-x-6 gap-y-2">
        <div class="max-w-2xl">
          <p class="eyebrow">{{ localize(ecosystem.eyebrow) }}</p>
          <h3 class="mt-2 text-balance text-lg font-semibold tracking-tight text-[var(--text)]">
            {{ localize(ecosystem.title) }}
          </h3>
        </div>
        <LocalLink
          :to="ecosystem.href"
          class="inline-flex min-h-9 items-center text-[0.8rem] text-[var(--color-accent)] hover:underline"
        >
          {{ localize(ecosystem.cta) }} →
        </LocalLink>
      </div>
      <p class="mt-3 max-w-3xl text-pretty text-[0.84rem] leading-relaxed text-[var(--text-muted)]">
        {{ localize(ecosystem.lead) }}
      </p>
      <dl class="mt-5 grid gap-x-6 gap-y-4 sm:grid-cols-3">
        <div v-for="item in ecosystem.items" :key="item.k">
          <dt class="font-mono text-[0.6rem] uppercase tracking-[0.1em] text-[var(--text-dim)]">
            {{ item.k }}
          </dt>
          <dd class="mt-1.5 text-[0.78rem] leading-snug text-[var(--text)]">
            {{ localize(item.v) }}
          </dd>
        </div>
      </dl>
      <p
        class="mt-5 border-t border-[var(--line)] pt-3 font-mono text-[0.68rem] leading-relaxed text-[var(--text-dim)]"
      >
        {{ localize(ecosystem.note) }}
      </p>
    </div>
  </section>
</template>
