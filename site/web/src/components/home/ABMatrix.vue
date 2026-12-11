<script setup lang="ts">
import { abMatrix, abRecent, type AbRecentRow } from '@/data/compare'
import {
  fieldCopy,
  fieldMedians,
  fieldQuality,
  fieldQualityRows,
  fieldQualityTotal,
  type FieldQualityRow,
} from '@/data/field'
import { useLocalized } from '@/i18n/useLocalized'
import { useReveal } from '@/composables/useReveal'

/**
 * The task-cost A/B matrix, shown in full.
 *
 * The homepage chart measures process overhead and says it is not task cost.
 * This is task cost, and it does not favour pir: upstream used fewer tokens
 * and less wall time in total. Keeping the losing result on the page is the
 * point — a comparison that only shows wins is marketing, not measurement.
 *
 * Below it sits the *other* A/B: the hidden-test quality suites, where the
 * direction reverses. Both tables are here because they measure different
 * things, and a page that kept only the flattering one would be a sales sheet.
 * Neither table's figures are typed here: the quality half reads the generated
 * `data/field-facts.json` via `data/field.ts`, so re-running the campaign
 * updates the page instead of leaving it to drift.
 */
const localize = useLocalized()
const { revealed } = useReveal('ab-matrix')
const { revealed: qualityRevealed } = useReveal('ab-quality')

const fmtTokens = (n: number): string =>
  n >= 1_000_000 ? `${(n / 1_000_000).toFixed(2)}M` : `${(n / 1_000).toFixed(1)}k`
const fmtTime = (s: number): string => (s >= 100 ? `${Math.round(s)}s` : `${s.toFixed(1)}s`)

/** Lower is better for both columns. */
const better = (pir: number, pi: number): boolean => pir < pi

/** The recent table is a tokens-first comparison. */
const winner = (row: AbRecentRow): 'pir' | 'pi' => (row.pir.tokens < row.pi.tokens ? 'pir' : 'pi')

/** The quality half, rendered only when a campaign produced one. */
const qualityCopy = fieldQuality ? fieldCopy.quality : null
const qualityRows = fieldQuality ? fieldQualityRows : []
const qualityTotal = fieldQuality ? fieldQualityTotal : null
const medians = fieldQuality ? fieldMedians : []

const qualitySource = fieldQuality
  ? `field-facts.json · ${fieldQuality.generatedAt.slice(0, 10)} · ${fieldQuality.model} · ` +
    `reference=100%, fixture<100% on all ${qualityRows.length} tasks`
  : ''

/** `passed/total` for one arm; an unscored leg reads as `not run`. */
function scoreOf(row: FieldQualityRow['pir']): string {
  if (!row || !row.modelCalled) return 'not run'
  return `${row.passed}/${row.total}`
}

/** `wall · tokens` under the score, the two cost facts a reader expects here. */
function detailOf(row: FieldQualityRow['pir']): string {
  if (!row || !row.modelCalled) return '—'
  return `${Math.round(row.wallMs / 1000)}s · ${fmtTokens(row.tokens)} tok`
}

/** Medians carry different units, so each row formats its own value. */
function formatMedian(row: { unit: string }, value: number | null | undefined): string {
  if (value == null) return '—'
  if (row.unit === 's') return `${Math.round(value / 1000)}s`
  if (row.unit === 'ms') return value >= 1000 ? `${(value / 1000).toFixed(2)}s` : `${Math.round(value)}ms`
  if (row.unit === 'tok') return fmtTokens(value)
  return `${value} ${row.unit}`
}
</script>

<template>
  <section id="ab" class="shell scroll-mt-24 py-16 sm:py-20">
    <div class="mb-8 max-w-2xl">
      <p class="eyebrow">{{ localize(abMatrix.eyebrow) }}</p>
      <h2
        class="mt-3 text-balance font-semibold leading-tight tracking-[-0.02em]"
        style="font-size: clamp(1.3rem, 2.2vw, 1.8rem)"
      >
        {{ localize(abMatrix.title) }}
      </h2>
      <p class="mt-3 text-pretty text-sm leading-relaxed text-[var(--text-muted)]">
        {{ localize(abMatrix.lead) }}
      </p>
    </div>

    <div
      data-reveal="ab-matrix"
      class="reveal overflow-hidden rounded-2xl border border-[var(--line)] bg-[var(--card)]"
      :class="{ 'is-in': revealed }"
    >
      <table class="hidden w-full border-collapse text-left sm:table">
        <caption class="sr-only">{{ localize(abMatrix.title) }}</caption>
        <thead>
          <tr
            class="border-b border-[var(--line)] bg-[var(--code-bg)] font-mono text-[0.6rem] uppercase tracking-[0.08em] text-[var(--text-dim)]"
          >
            <th scope="col" class="px-4 py-2.5 font-normal">
              {{ localize(abMatrix.columns.taskClass) }}
            </th>
            <th scope="col" class="px-2 py-2.5 font-normal">
              {{ localize(abMatrix.columns.runs) }}
            </th>
            <th scope="colgroup" colspan="2" class="px-2 py-2.5 text-center font-normal">
              {{ localize(abMatrix.columns.tokens) }}
            </th>
            <th scope="colgroup" colspan="2" class="px-2 py-2.5 text-center font-normal">
              {{ localize(abMatrix.columns.time) }}
            </th>
          </tr>
          <tr class="border-b border-[var(--line)] font-mono text-[0.6rem] text-[var(--text-dim)]">
            <th aria-hidden="true"></th>
            <th aria-hidden="true"></th>
            <th scope="col" class="px-2 py-1.5 text-right font-normal text-[var(--color-accent)]">
              pir
            </th>
            <th scope="col" class="px-2 py-1.5 text-right font-normal">pi</th>
            <th scope="col" class="px-2 py-1.5 text-right font-normal text-[var(--color-accent)]">
              pir
            </th>
            <th scope="col" class="px-2 py-1.5 text-right font-normal">pi</th>
          </tr>
        </thead>
        <tbody>
          <tr
            v-for="row in abMatrix.rows"
            :key="row.id"
            class="border-b border-[var(--line)] last:border-0"
            :class="row.total ? 'bg-[var(--code-bg)]/60' : ''"
          >
            <th scope="row" class="px-4 py-2.5 text-[0.78rem] font-normal text-[var(--text)]">
              {{ localize(row.label) }}
            </th>
            <td class="px-2 py-2.5 font-mono text-[0.7rem] tabular-nums text-[var(--text-dim)]">
              {{ row.runs }}
            </td>
            <td
              class="px-2 py-2.5 text-right font-mono text-[0.72rem] tabular-nums"
              :class="better(row.pir.tokens, row.pi.tokens) ? 'text-[var(--color-accent)]' : 'text-[var(--text)]'"
            >
              {{ fmtTokens(row.pir.tokens) }}
            </td>
            <td class="px-2 py-2.5 text-right font-mono text-[0.72rem] tabular-nums text-[var(--text-muted)]">
              {{ fmtTokens(row.pi.tokens) }}
            </td>
            <td
              class="px-2 py-2.5 text-right font-mono text-[0.72rem] tabular-nums"
              :class="better(row.pir.seconds, row.pi.seconds) ? 'text-[var(--color-accent)]' : 'text-[var(--text)]'"
            >
              {{ fmtTime(row.pir.seconds) }}
            </td>
            <td class="px-2 py-2.5 text-right font-mono text-[0.72rem] tabular-nums text-[var(--text-muted)]">
              {{ fmtTime(row.pi.seconds) }}
            </td>
          </tr>
        </tbody>
      </table>

      <!-- Below sm the six-column table stops fitting; the same numbers become
           a stacked list instead of a horizontal scroll area. -->
      <div class="divide-y divide-[var(--line)] sm:hidden">
        <div
          v-for="row in abMatrix.rows"
          :key="row.id"
          class="px-4 py-3"
          :class="row.total ? 'bg-[var(--code-bg)]/60' : ''"
        >
          <div class="flex items-baseline justify-between gap-3">
            <span class="text-[0.8rem] text-[var(--text)]">{{ localize(row.label) }}</span>
            <span class="font-mono text-[0.64rem] tabular-nums text-[var(--text-dim)]">
              {{ row.runs }}
            </span>
          </div>
          <dl class="mt-2 grid grid-cols-[3.4rem_1fr_1fr] gap-x-2 gap-y-0.5 font-mono text-[0.68rem] tabular-nums">
            <dt aria-hidden="true"></dt>
            <dd class="text-[var(--color-accent)]">pir</dd>
            <dd class="text-[var(--text-dim)]">pi</dd>
            <dt class="text-[var(--text-dim)]">{{ localize(abMatrix.columns.tokens) }}</dt>
            <dd
              :class="better(row.pir.tokens, row.pi.tokens) ? 'text-[var(--color-accent)]' : 'text-[var(--text)]'"
            >
              {{ fmtTokens(row.pir.tokens) }}
            </dd>
            <dd class="text-[var(--text-muted)]">{{ fmtTokens(row.pi.tokens) }}</dd>
            <dt class="text-[var(--text-dim)]">{{ localize(abMatrix.columns.time) }}</dt>
            <dd
              :class="better(row.pir.seconds, row.pi.seconds) ? 'text-[var(--color-accent)]' : 'text-[var(--text)]'"
            >
              {{ fmtTime(row.pir.seconds) }}
            </dd>
            <dd class="text-[var(--text-muted)]">{{ fmtTime(row.pi.seconds) }}</dd>
          </dl>
        </div>
      </div>

      <p
        class="border-t border-[var(--line)] px-4 py-2.5 font-mono text-[0.62rem] leading-relaxed text-[var(--text-dim)]"
      >
        {{ localize(abMatrix.source) }}
      </p>
    </div>

    <div class="mt-4 grid gap-3 lg:grid-cols-2">
      <p class="card px-4 py-3.5 text-[0.8rem] leading-relaxed text-[var(--text-muted)]">
        <span class="font-medium text-[var(--text)]">{{ localize(abMatrix.verdictLabel) }}</span>
        {{ localize(abMatrix.verdict) }}
      </p>
      <p class="card px-4 py-3.5 text-[0.8rem] leading-relaxed text-[var(--text-muted)]">
        <span class="font-medium text-[var(--text)]">{{ localize(abMatrix.qualityLabel) }}</span>
        {{ localize(abMatrix.quality) }}
      </p>
    </div>

    <div class="mt-6 overflow-hidden rounded-2xl border border-[var(--line)] bg-[var(--card)]">
      <div class="border-b border-[var(--line)] px-4 py-3 sm:px-5">
        <h3 class="text-sm font-semibold text-[var(--text)]">{{ localize(abRecent.title) }}</h3>
        <p class="mt-1 text-[0.78rem] leading-relaxed text-[var(--text-muted)]">
          {{ localize(abRecent.lead) }}
        </p>
      </div>

      <table class="hidden w-full border-collapse text-left sm:table">
        <thead>
          <tr
            class="border-b border-[var(--line)] font-mono text-[0.6rem] uppercase tracking-[0.08em] text-[var(--text-dim)]"
          >
            <th scope="col" class="px-4 py-2 font-normal">{{ localize(abRecent.columns.run) }}</th>
            <th scope="col" class="px-3 py-2 text-right font-normal text-[var(--color-accent)]">
              {{ localize(abRecent.columns.pir) }}
            </th>
            <th scope="col" class="px-3 py-2 text-right font-normal">
              {{ localize(abRecent.columns.pi) }}
            </th>
            <th scope="col" class="px-3 py-2 text-right font-normal">
              {{ localize(abRecent.columns.winner) }}
            </th>
          </tr>
        </thead>
        <tbody>
          <tr
            v-for="row in abRecent.rows"
            :key="row.id"
            class="border-b border-[var(--line)] last:border-0"
          >
            <th scope="row" class="px-4 py-2.5 text-[0.76rem] font-normal text-[var(--text)]">
              <span class="font-mono text-[0.66rem] text-[var(--text-dim)]">{{ row.date }}</span>
              <span class="ml-2">{{ localize(row.context) }}</span>
            </th>
            <td
              class="px-3 py-2.5 text-right font-mono text-[0.7rem] tabular-nums"
              :class="winner(row) === 'pir' ? 'text-[var(--color-accent)]' : 'text-[var(--text-muted)]'"
            >
              {{ fmtTokens(row.pir.tokens) }} <span class="text-[var(--text-dim)]">/</span>
              {{ row.pir.turns }} <span class="text-[var(--text-dim)]">/</span>
              {{ fmtTime(row.pir.seconds) }}
            </td>
            <td
              class="px-3 py-2.5 text-right font-mono text-[0.7rem] tabular-nums"
              :class="winner(row) === 'pi' ? 'text-[var(--text)]' : 'text-[var(--text-muted)]'"
            >
              {{ fmtTokens(row.pi.tokens) }} <span class="text-[var(--text-dim)]">/</span>
              {{ row.pi.turns }} <span class="text-[var(--text-dim)]">/</span>
              {{ fmtTime(row.pi.seconds) }}
            </td>
            <td
              class="px-3 py-2.5 text-right font-mono text-[0.64rem] uppercase"
              :class="winner(row) === 'pir' ? 'text-[var(--color-accent)]' : 'text-[var(--text-dim)]'"
            >
              {{ winner(row) }}
            </td>
          </tr>
        </tbody>
      </table>

      <div class="divide-y divide-[var(--line)] sm:hidden">
        <div v-for="row in abRecent.rows" :key="row.id" class="px-4 py-3">
          <div class="flex items-baseline justify-between gap-3">
            <span class="text-[0.76rem] text-[var(--text)]">
              <span class="font-mono text-[0.64rem] text-[var(--text-dim)]">{{ row.date }}</span>
              <span class="ml-1.5">{{ localize(row.context) }}</span>
            </span>
            <span
              class="font-mono text-[0.62rem] uppercase"
              :class="winner(row) === 'pir' ? 'text-[var(--color-accent)]' : 'text-[var(--text-dim)]'"
            >
              {{ winner(row) }}
            </span>
          </div>
          <dl
            class="mt-2 grid grid-cols-[4.6rem_1fr] gap-x-2 gap-y-1 font-mono text-[0.68rem] tabular-nums"
          >
            <dt class="text-[var(--color-accent)]">pir normal</dt>
            <dd>
              {{ fmtTokens(row.pir.tokens) }} / {{ row.pir.turns }} /
              {{ fmtTime(row.pir.seconds) }}
            </dd>
            <dt class="text-[var(--text-dim)]">pi</dt>
            <dd>
              {{ fmtTokens(row.pi.tokens) }} / {{ row.pi.turns }} /
              {{ fmtTime(row.pi.seconds) }}
            </dd>
          </dl>
        </div>
      </div>

      <p
        class="border-t border-[var(--line)] px-4 py-2.5 font-mono text-[0.6rem] leading-relaxed text-[var(--text-dim)]"
      >
        {{ localize(abRecent.source) }}
      </p>
    </div>

    <p class="mt-3 max-w-3xl text-[0.72rem] leading-relaxed text-[var(--text-dim)]">
      {{ localize(abMatrix.limit) }}
    </p>

    <!-- The other A/B: hidden-test quality. Numbers come from data/field.ts,
         which reads the generated field-facts.json, so a re-run restates it. -->
    <template v-if="qualityRows.length && qualityCopy">
      <div class="mt-12 max-w-2xl">
        <p class="eyebrow">{{ localize(qualityCopy.eyebrow) }}</p>
        <h2
          class="mt-3 text-balance font-semibold leading-tight tracking-[-0.02em]"
          style="font-size: clamp(1.3rem, 2.2vw, 1.8rem)"
        >
          {{ localize(qualityCopy.title) }}
        </h2>
        <p class="mt-3 text-pretty text-sm leading-relaxed text-[var(--text-muted)]">
          {{ localize(qualityCopy.lead) }}
        </p>
      </div>

      <div
        data-reveal="ab-quality"
        class="reveal mt-6 overflow-hidden rounded-2xl border border-[var(--line)] bg-[var(--card)]"
        :class="{ 'is-in': qualityRevealed }"
      >
        <table class="hidden w-full border-collapse text-left sm:table">
          <caption class="sr-only">{{ localize(qualityCopy.title) }}</caption>
          <thead>
            <tr
              class="border-b border-[var(--line)] bg-[var(--code-bg)] font-mono text-[0.6rem] uppercase tracking-[0.08em] text-[var(--text-dim)]"
            >
              <th scope="col" class="px-4 py-2.5 font-normal">{{ localize(qualityCopy.columns.task) }}</th>
              <th scope="col" class="px-3 py-2.5 text-right font-normal text-[var(--color-accent)]">
                {{ localize(qualityCopy.columns.pir) }}
              </th>
              <th scope="col" class="px-3 py-2.5 text-right font-normal">
                {{ localize(qualityCopy.columns.pi) }}
              </th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="row in qualityRows" :key="row.task" class="border-b border-[var(--line)]">
              <th scope="row" class="px-4 py-2 text-[0.76rem] font-normal text-[var(--text)]">
                <span class="font-mono">{{ row.task }}</span>
              </th>
              <td class="px-3 py-2 text-right">
                <span
                  class="font-mono text-[0.74rem] font-semibold tabular-nums"
                  :class="row.pirAhead ? 'text-[var(--color-accent)]' : 'text-[var(--text)]'"
                >
                  {{ scoreOf(row.pir) }}
                </span>
                <span class="mt-0.5 block font-mono text-[0.6rem] tabular-nums text-[var(--text-dim)]">
                  {{ detailOf(row.pir) }}
                </span>
              </td>
              <td class="px-3 py-2 text-right">
                <span
                  class="font-mono text-[0.74rem] font-semibold tabular-nums"
                  :class="row.piAhead ? 'text-[var(--text)]' : 'text-[var(--text-muted)]'"
                >
                  {{ scoreOf(row.pi) }}
                </span>
                <span class="mt-0.5 block font-mono text-[0.6rem] tabular-nums text-[var(--text-dim)]">
                  {{ detailOf(row.pi) }}<template v-if="row.pi && !row.pi.stallFree"> · stalled</template>
                </span>
              </td>
            </tr>
            <tr v-if="qualityTotal" class="bg-[var(--code-bg)]/60">
              <th scope="row" class="px-4 py-2.5 text-[0.76rem] font-medium text-[var(--text)]">
                {{ localize(qualityCopy.totalLabel) }}
              </th>
              <td class="px-3 py-2.5 text-right font-mono text-[0.74rem] font-semibold tabular-nums text-[var(--color-accent)]">
                {{ qualityTotal.pir }}
              </td>
              <td class="px-3 py-2.5 text-right font-mono text-[0.74rem] font-semibold tabular-nums text-[var(--text)]">
                {{ qualityTotal.pi }}
              </td>
            </tr>
          </tbody>
        </table>

        <div class="divide-y divide-[var(--line)] sm:hidden">
          <div v-for="row in qualityRows" :key="row.task" class="px-4 py-2.5">
            <div class="flex items-baseline justify-between gap-3">
              <span class="font-mono text-[0.74rem] text-[var(--text)]">{{ row.task }}</span>
              <span class="font-mono text-[0.68rem] tabular-nums">
                <span :class="row.pirAhead ? 'text-[var(--color-accent)]' : 'text-[var(--text)]'">{{ scoreOf(row.pir) }}</span>
                <span class="text-[var(--text-dim)]"> / </span>
                <span :class="row.piAhead ? 'text-[var(--text)]' : 'text-[var(--text-muted)]'">{{ scoreOf(row.pi) }}</span>
              </span>
            </div>
            <p class="mt-1 font-mono text-[0.6rem] tabular-nums text-[var(--text-dim)]">
              pir {{ detailOf(row.pir) }} · pi {{ detailOf(row.pi) }}<template v-if="row.pi && !row.pi.stallFree"> · stalled</template>
            </p>
          </div>
          <div v-if="qualityTotal" class="flex items-baseline justify-between gap-3 bg-[var(--code-bg)]/60 px-4 py-2.5">
            <span class="text-[0.74rem] font-medium text-[var(--text)]">{{ localize(qualityCopy.totalLabel) }}</span>
            <span class="font-mono text-[0.7rem] font-semibold tabular-nums">
              <span class="text-[var(--color-accent)]">{{ qualityTotal.pir }}</span>
              <span class="text-[var(--text-dim)]"> / </span>
              <span class="text-[var(--text)]">{{ qualityTotal.pi }}</span>
            </span>
          </div>
        </div>

        <p
          class="border-t border-[var(--line)] px-4 py-2.5 font-mono text-[0.6rem] leading-relaxed text-[var(--text-dim)]"
        >
          {{ qualitySource }}
        </p>
      </div>

      <p class="mt-4 card px-4 py-3.5 text-[0.8rem] leading-relaxed text-[var(--text-muted)]">
        {{ localize(qualityCopy.verdict) }}
      </p>

      <template v-if="medians.length">
        <p class="mt-6 text-sm font-semibold tracking-tight text-[var(--text)]">
          {{ localize(qualityCopy.mediansTitle) }}
        </p>
        <dl class="mt-2 grid grid-cols-2 gap-2 sm:grid-cols-4">
          <div v-for="m in medians" :key="m.key" class="card px-3 py-2.5">
            <dt class="font-mono text-[0.56rem] uppercase tracking-[0.08em] text-[var(--text-dim)]">
              {{ m.key }}
            </dt>
            <dd class="mt-1 font-mono text-[0.7rem] tabular-nums">
              <span :class="m.pirAhead ? 'text-[var(--color-accent)]' : 'text-[var(--text)]'">{{ formatMedian(m, m.pir) }}</span>
              <span class="text-[var(--text-dim)]"> / </span>
              <span :class="m.piAhead ? 'text-[var(--text)]' : 'text-[var(--text-muted)]'">{{ formatMedian(m, m.pi) }}</span>
            </dd>
          </div>
        </dl>
        <p class="mt-2 font-mono text-[0.6rem] leading-relaxed text-[var(--text-dim)]">
          {{ localize(qualityCopy.mediansNote) }}
        </p>
      </template>

      <p class="mt-3 max-w-3xl text-[0.72rem] leading-relaxed text-[var(--text-dim)]">
        {{ localize(qualityCopy.limit) }}
      </p>
    </template>
  </section>
</template>
