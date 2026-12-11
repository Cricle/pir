<script setup lang="ts">
import { computed } from 'vue'
import {
  fieldCopy,
  fieldCost,
  fieldCurve,
  fieldData,
  fieldFrames,
  fieldProofs,
  fieldScore,
  fieldWaves,
  fieldQuality,
  fieldMedians,
  hasFieldData,
  type FieldWave,
} from '@/data/field'
import { useLocalized } from '@/i18n/useLocalized'
import { useReveal } from '@/composables/useReveal'
import LocalLink from '@/components/ui/LocalLink.vue'

/**
 * The field campaign, drawn rather than asserted.
 *
 * Every figure comes from `data/field-facts.json`, which `scripts/perf/
 * field_facts.py` generates out of the campaign's own artefacts. There is not
 * one hand-typed number in this file: re-running a campaign rewrites the JSON
 * and this section follows. `hasFieldData` is false when no campaign has been
 * recorded, and the section then renders nothing rather than a stale figure.
 *
 * Three things need to be a picture and not a paragraph: the wave scoreboard,
 * the cache curve (the average hides the shape), and the frames (the claim is
 * about a UI, and text is the only honest way to show text).
 *
 * Motion is one-way and opt-in. `pathLength="100"` normalises the dash maths so
 * the draw works at any width without measuring the path; a renderer without an
 * animation clock gets the finished state from the stylesheet's
 * `[data-motion="off"]` rule.
 */
const localize = useLocalized()
const { revealed } = useReveal('field-evidence')

const WIDTH = 560
const HEIGHT = 190
const PAD_X = 34
const PAD_Y = 18

const plot = computed(() => {
  const points = fieldCurve
  const last = points[points.length - 1]
  if (!last) return null
  const x = (turn: number): number =>
    PAD_X + ((WIDTH - PAD_X * 2) * (turn - 1)) / Math.max(last.turn - 1, 1)
  const y = (percent: number): number => PAD_Y + (HEIGHT - PAD_Y * 2) * (1 - percent / 100)
  const line = (key: 'turnHit' | 'cumulative'): string =>
    points
      .map((point, index) => `${index === 0 ? 'M' : 'L'}${x(point.turn).toFixed(1)},${y(point[key]).toFixed(1)}`)
      .join(' ')
  return {
    width: WIDTH,
    height: HEIGHT,
    padX: PAD_X,
    perTurn: line('turnHit'),
    cumulative: line('cumulative'),
    dots: points.map((point) => ({
      key: point.turn,
      cx: x(point.turn),
      cy: y(point.cumulative),
    })),
    grid: [0, 25, 50, 75, 100].map((value) => ({ value, y: y(value) })),
    x: x,
    y: y,
    last,
  }
})

/** Turn 2 is the one worth quoting: a cold turn, then a related follow-up. */
const secondTurn = computed(() => fieldCurve[1] ?? null)

const fmtPercent = (value: number | null | undefined): string =>
  value == null ? '—' : `${value.toFixed(1)}%`
const fmtMs = (value: number | null | undefined): string =>
  value == null ? '—' : value >= 1000 ? `${(value / 1000).toFixed(2)} s` : `${Math.round(value)} ms`
const fmtTokens = (value: number | null | undefined): string =>
  value == null ? '—' : value >= 1_000_000 ? `${(value / 1_000_000).toFixed(2)}M` : `${Math.round(value / 1000)}k`

const waveClass = (wave: FieldWave): string =>
  wave.id === 'A' ? 'text-[var(--text-dim)]' : 'text-[var(--text)]'

/** Paired medians; the rows are built in `data/field.ts` from the same JSON. */
const medians = fieldQuality ? fieldMedians : []

/** Each median row carries its own unit, so formatting lives with the row. */
function medianText(row: { unit: string }, value: number | null | undefined): string {
  if (value == null) return '—'
  if (row.unit === 's') return `${Math.round(value / 1000)}s`
  if (row.unit === 'ms') return fmtMs(value)
  if (row.unit === 'tok') return fmtTokens(value)
  return `${value} ${row.unit}`
}
</script>

<template>
  <section v-if="hasFieldData && fieldScore" id="field" class="shell scroll-mt-24 py-14 sm:py-20">
    <div class="mb-8 max-w-2xl">
      <p class="eyebrow">{{ localize(fieldCopy.eyebrow) }}</p>
      <h2
        class="mt-3 text-balance font-semibold leading-tight tracking-[-0.02em]"
        style="font-size: clamp(1.3rem, 2.2vw, 1.8rem)"
      >
        {{ localize(fieldCopy.title) }}
      </h2>
      <p class="mt-3 text-pretty text-sm leading-relaxed text-[var(--text-muted)]">
        {{ localize(fieldCopy.lead) }}
      </p>
    </div>

    <div data-reveal="field-evidence" class="reveal space-y-3" :class="{ 'is-in': revealed }">
      <!-- Scoreboard: what ran, wave by wave, and how much of it hit a gateway. -->
      <div class="overflow-hidden rounded-2xl border border-[var(--line)] bg-[var(--card)]">
        <div class="flex flex-wrap items-end justify-between gap-3 border-b border-[var(--line)] px-5 py-4">
          <div>
            <p class="font-mono text-[0.6rem] uppercase tracking-[0.1em] text-[var(--text-dim)]">
              {{ localize(fieldCopy.scoreLabel) }}
            </p>
            <p class="mt-1 font-mono text-3xl font-semibold leading-none tabular-nums text-[var(--color-accent)]">
              {{ fieldScore.passed }}<span class="text-[var(--text-dim)]">/</span>{{ fieldScore.total }}
            </p>
            <p class="mt-1.5 max-w-md text-[0.76rem] leading-snug text-[var(--text-muted)]">
              {{ localize(fieldCopy.scoreNote) }}
            </p>
            <p class="mt-1.5 font-mono text-[0.62rem] text-[var(--text-dim)]">
              {{ fieldScore.real }} {{ localize(fieldCopy.real) }} ·
              {{ fieldScore.mock }} {{ localize(fieldCopy.hermetic) }} ·
              {{ fieldScore.artifactGated }} {{ localize(fieldCopy.diskGated) }}
            </p>
          </div>
          <div class="w-full max-w-[16rem]">
            <div class="h-2 overflow-hidden rounded-full bg-[var(--card-hover)]">
              <div
                data-bar
                class="block h-full rounded-full bg-[var(--color-accent)]"
                :style="{ transform: `scaleX(${revealed ? fieldScore.ratio : 0})` }"
              />
            </div>
            <p class="mt-1.5 text-right font-mono text-[0.62rem] text-[var(--text-dim)]">
              {{ Math.round(fieldScore.ratio * 100) }}%
            </p>
          </div>
        </div>

        <ul class="divide-y divide-[var(--line)]">
          <li
            v-for="wave in fieldWaves"
            :key="wave.id"
            class="grid grid-cols-[2.4rem_1fr_auto] items-center gap-3 px-5 py-2.5"
          >
            <span class="font-mono text-[0.7rem] font-semibold" :class="waveClass(wave)">{{ wave.id }}</span>
            <span class="text-[0.8rem] leading-snug text-[var(--text-muted)]">{{ localize(wave.label) }}</span>
            <span class="font-mono text-[0.76rem] tabular-nums text-[var(--text)]">
              {{ wave.passed }}/{{ wave.total }}
            </span>
          </li>
        </ul>
      </div>

      <div class="grid gap-3 lg:grid-cols-2">
        <!-- Proofs: every on-disk assertion, quoted as recorded. -->
        <div class="rounded-2xl border border-[var(--line)] bg-[var(--card)] p-5">
          <h3 class="text-sm font-semibold tracking-tight text-[var(--text)]">
            {{ localize(fieldCopy.proofsTitle) }}
          </h3>
          <p class="mt-1.5 text-[0.72rem] leading-relaxed text-[var(--text-dim)]">
            {{ localize(fieldCopy.proofsLead) }}
          </p>
          <ul class="mt-3 space-y-2">
            <li
              v-for="proof in fieldProofs"
              :key="`${proof.scenario}-${proof.gate}`"
              class="border-t border-[var(--line)] pt-2 first:border-t-0 first:pt-0"
            >
              <p class="flex flex-wrap items-baseline gap-x-2 font-mono text-[0.66rem]">
                <span class="text-[var(--text)]">{{ proof.scenario }}</span>
                <span class="text-[var(--text-dim)]">·</span>
                <span class="text-[var(--color-accent)]">{{ proof.gate }}</span>
              </p>
              <p class="mt-0.5 font-mono text-[0.64rem] leading-relaxed text-[var(--text-dim)]">
                {{ proof.detail }}
              </p>
            </li>
          </ul>
        </div>

        <!-- Cost: the grand totals, real runs only. -->
        <div class="rounded-2xl border border-[var(--line)] bg-[var(--card)] p-5">
          <h3 class="text-sm font-semibold tracking-tight text-[var(--text)]">
            {{ localize(fieldCopy.costTitle) }}
          </h3>
          <dl class="mt-3 grid grid-cols-2 gap-x-4 gap-y-3 sm:grid-cols-3">
            <div v-for="row in fieldCost" :key="row.key">
              <dt class="font-mono text-[0.58rem] uppercase tracking-[0.08em] text-[var(--text-dim)]">
                {{ localize(fieldCopy.metrics[row.key]) }}
              </dt>
              <dd class="mt-0.5 font-mono text-[0.95rem] font-semibold tabular-nums text-[var(--text)]">
                {{ row.value }}
              </dd>
            </div>
          </dl>
          <p class="mt-4 border-t border-[var(--line)] pt-3 font-mono text-[0.62rem] leading-relaxed text-[var(--text-dim)]">
            {{ localize(fieldCopy.costNote) }}
          </p>
        </div>
      </div>

      <!-- The curve: per-turn hit rate against the cumulative line. -->
      <div v-if="plot" class="rounded-2xl border border-[var(--line)] bg-[var(--card)] p-5">
        <div class="flex flex-wrap items-baseline justify-between gap-2">
          <h3 class="text-sm font-semibold tracking-tight text-[var(--text)]">
            {{ localize(fieldCopy.cacheTitle) }}
          </h3>
          <div class="flex items-center gap-4 font-mono text-[0.62rem] text-[var(--text-dim)]">
            <span class="flex items-center gap-1.5">
              <span class="inline-block h-0.5 w-4 rounded bg-[var(--color-accent)]" aria-hidden="true"></span>
              {{ localize(fieldCopy.legendCumulative) }}
            </span>
            <span class="flex items-center gap-1.5">
              <span class="inline-block h-0.5 w-4 rounded bg-[var(--text-dim)]/50" aria-hidden="true"></span>
              {{ localize(fieldCopy.legendPerTurn) }}
            </span>
          </div>
        </div>
        <p class="mt-1.5 max-w-2xl text-[0.76rem] leading-relaxed text-[var(--text-muted)]">
          {{ localize(fieldCopy.cacheLead) }}
        </p>

        <svg
          :viewBox="`0 0 ${plot.width} ${plot.height}`"
          class="mt-4 h-auto w-full"
          role="img"
          aria-label="Prompt-cache hit rate per turn, cumulative"
        >
          <g>
            <line
              v-for="line in plot.grid"
              :key="line.value"
              :x1="plot.padX"
              :x2="plot.width - plot.padX"
              :y1="line.y"
              :y2="line.y"
              stroke="currentColor"
              class="text-[var(--line)]"
              stroke-width="1"
            />
            <text
              v-for="line in plot.grid"
              :key="`label-${line.value}`"
              :x="plot.padX - 6"
              :y="line.y + 3"
              text-anchor="end"
              class="fill-current font-mono text-[var(--text-dim)]"
              font-size="8"
            >
              {{ line.value }}
            </text>
          </g>

          <path
            :d="plot.perTurn"
            fill="none"
            stroke="currentColor"
            class="text-[var(--text-dim)]/45"
            stroke-width="1.5"
            pathLength="100"
            :style="{
              strokeDasharray: 100,
              strokeDashoffset: revealed ? 0 : 100,
              transition: 'stroke-dashoffset 900ms var(--ease-out-soft) 150ms',
            }"
          />
          <path
            :d="plot.cumulative"
            fill="none"
            stroke="currentColor"
            class="text-[var(--color-accent)]"
            stroke-width="2.5"
            stroke-linecap="round"
            pathLength="100"
            :style="{
              strokeDasharray: 100,
              strokeDashoffset: revealed ? 0 : 100,
              transition: 'stroke-dashoffset 1100ms var(--ease-out-soft)',
            }"
          />
          <circle
            v-for="dot in plot.dots"
            :key="dot.key"
            :cx="dot.cx"
            :cy="dot.cy"
            r="2.6"
            fill="currentColor"
            class="text-[var(--color-accent)]"
            :style="{ opacity: revealed ? 1 : 0, transition: 'opacity 400ms linear 700ms' }"
          />
          <text
            :x="plot.x(plot.last.turn) - 4"
            :y="plot.y(plot.last.cumulative) - 8"
            text-anchor="end"
            class="fill-current font-mono font-semibold text-[var(--color-accent)]"
            font-size="9"
          >
            {{ fmtPercent(plot.last.cumulative) }}
          </text>
          <text
            :x="plot.padX"
            :y="plot.height - 4"
            text-anchor="start"
            class="fill-current font-mono text-[var(--text-dim)]"
            font-size="8"
          >
            {{ localize(fieldCopy.turnWord).replace('{n}', String(fieldCurve[0]?.turn)) }}
          </text>
          <text
            :x="plot.width - plot.padX"
            :y="plot.height - 4"
            text-anchor="end"
            class="fill-current font-mono text-[var(--text-dim)]"
            font-size="8"
          >
            {{ localize(fieldCopy.turnWord).replace('{n}', String(plot.last.turn)) }}
          </text>
        </svg>

        <p
          v-if="secondTurn"
          class="mt-2 font-mono text-[0.62rem] leading-relaxed text-[var(--text-dim)]"
        >
          {{
            localize(fieldCopy.secondTurnNote)
              .replace('{turn}', String(secondTurn.turn))
              .replace('{input}', secondTurn.input.toLocaleString('en-US'))
              .replace('{cached}', secondTurn.cacheRead.toLocaleString('en-US'))
              .replace('{hit}', fmtPercent(secondTurn.turnHit))
          }}
        </p>
      </div>

      <!-- Recorded frames from one session. -->
      <div v-if="fieldFrames.length" class="rounded-2xl border border-[var(--line)] bg-[var(--card)] p-5">
        <h3 class="text-sm font-semibold tracking-tight text-[var(--text)]">
          {{ localize(fieldCopy.framesTitle) }}
        </h3>
        <p class="mt-1.5 max-w-2xl text-[0.76rem] leading-relaxed text-[var(--text-muted)]">
          {{ localize(fieldCopy.framesLead) }}
        </p>
        <div class="mt-4 grid gap-2.5 lg:grid-cols-3">
          <figure
            v-for="frame in fieldFrames"
            :key="frame.id"
            class="overflow-hidden rounded-lg border border-[var(--line)] bg-[var(--code-bg)]"
          >
            <figcaption
              class="border-b border-[var(--line)] px-3 py-1.5 font-mono text-[0.58rem] uppercase tracking-[0.08em] text-[var(--text-dim)]"
            >
              {{ localize(frame.caption) }}
            </figcaption>
            <pre class="whitespace-pre-wrap break-words px-3 py-2.5 font-mono text-[0.62rem] leading-[1.5] text-[var(--text-muted)]"><code>{{ frame.lines.join('\n') }}</code></pre>
          </figure>
        </div>
      </div>

      <!-- Medians from the same run, so the reader has the shape of the trade. -->
      <div v-if="medians.length" class="rounded-2xl border border-[var(--line)] bg-[var(--card)] p-5">
        <h3 class="text-sm font-semibold tracking-tight text-[var(--text)]">
          {{ localize(fieldCopy.mediansTitle) }}
        </h3>
        <dl class="mt-3 grid grid-cols-2 gap-2 sm:grid-cols-4">
          <div
            v-for="row in medians"
            :key="row.key"
            class="rounded-lg border border-[var(--line)] px-3 py-2.5"
          >
            <dt class="font-mono text-[0.56rem] uppercase tracking-[0.08em] text-[var(--text-dim)]">
              {{ row.key }}
            </dt>
            <dd class="mt-1 font-mono text-[0.7rem] tabular-nums">
              <span :class="row.pirAhead ? 'text-[var(--color-accent)]' : 'text-[var(--text)]'">
                {{ medianText(row, row.pir) }}
              </span>
              <span class="text-[var(--text-dim)]"> / </span>
              <span :class="row.piAhead ? 'text-[var(--text)]' : 'text-[var(--text-muted)]'">
                {{ medianText(row, row.pi) }}
              </span>
            </dd>
          </div>
        </dl>
        <p class="mt-3 font-mono text-[0.6rem] leading-relaxed text-[var(--text-dim)]">
          {{ localize(fieldCopy.mediansNote) }}
        </p>
      </div>

      <p class="max-w-3xl text-[0.72rem] leading-relaxed text-[var(--text-dim)]">
        {{ localize(fieldCopy.qualityNote) }}
      </p>
      <p class="max-w-3xl text-[0.72rem] leading-relaxed text-[var(--text-dim)]">
        {{ localize(fieldCopy.limit) }}
      </p>
    </div>

    <div class="mt-5 flex flex-wrap items-center justify-between gap-3 border-t border-[var(--line)] pt-4">
      <p class="font-mono text-[0.64rem] text-[var(--text-dim)]">
        {{ localize(fieldCopy.source) }} · {{ fieldData.campaign_id }} · {{ fieldData.model }}
      </p>
      <LocalLink
        :to="fieldCopy.href"
        class="inline-flex min-h-9 items-center text-[0.82rem] text-[var(--color-accent)] hover:underline"
      >
        {{ localize(fieldCopy.cta) }} →
      </LocalLink>
    </div>
  </section>
</template>