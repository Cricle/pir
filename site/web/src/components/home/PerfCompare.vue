<script setup lang="ts">
import { perfCompare } from '@/data/compare'
import { useLocalized } from '@/i18n/useLocalized'
import { useReveal } from '@/composables/useReveal'
import LocalLink from '@/components/ui/LocalLink.vue'

/**
 * The landing page's evidence block: four numbers a reader can reproduce.
 *
 * It used to be a bar chart of session-reopen milliseconds against upstream pi.
 * That chart could not be re-run (the npm tree is not vendored here) and its
 * values had drifted from the build, so it claimed 93 MB for a 77.5 MiB binary.
 * A measurement nobody can check is a claim, not evidence — so the shape
 * changed with the data: each card carries its own value, what it means, and
 * the command that prints it, and the block ends with one copyable command.
 */
const localize = useLocalized()
const { revealed } = useReveal('perf-compare')

async function copyCommand(): Promise<void> {
  try {
    await navigator.clipboard.writeText(perfCompare.reproduce.command)
  } catch {
    // Clipboard access can be denied; the command is selectable in the <code>.
  }
}
</script>

<template>
  <section id="performance" class="shell scroll-mt-24 py-12 sm:py-16">
    <div class="grid gap-8 lg:grid-cols-[1fr_1.4fr] lg:items-start">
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

      <div data-reveal="perf-compare" class="reveal" :class="{ 'is-in': revealed }">
        <dl class="grid gap-3 sm:grid-cols-2">
          <div
            v-for="(fact, index) in perfCompare.facts"
            :key="fact.value"
            class="card flex flex-col gap-2 border-l-2 border-l-[var(--color-accent)]/60 px-4 py-4"
            :style="{ transitionDelay: `${index * 60}ms` }"
          >
            <dt
              class="font-mono text-2xl font-semibold leading-none tabular-nums text-[var(--color-accent)] sm:text-3xl"
            >
              {{ fact.value }}
            </dt>
            <dd class="text-[0.8rem] leading-relaxed text-[var(--text-muted)]">
              {{ localize(fact.label) }}
            </dd>
            <dd class="font-mono text-[0.62rem] uppercase tracking-[0.06em] text-[var(--text-dim)]">
              {{ localize(fact.note) }}
            </dd>
          </div>
        </dl>

        <div
          class="mt-3 flex items-stretch overflow-hidden rounded-xl border border-[var(--line)] bg-[var(--code-bg)]"
        >
          <code class="scroll-x flex-1 px-4 py-3 font-mono text-[0.74rem] text-[var(--text)]">
            <span class="select-none text-[var(--text-dim)]">$ </span>{{ perfCompare.reproduce.command }}
          </code>
          <button
            type="button"
            class="flex w-11 shrink-0 items-center justify-center border-l border-[var(--line)] text-[0.7rem] text-[var(--text-muted)] transition-colors hover:bg-[var(--card-hover)] hover:text-[var(--text)]"
            aria-label="Copy the reproduce command"
            @click="copyCommand"
          >
            ⧉
          </button>
        </div>

        <p class="mt-2.5 font-mono text-[0.62rem] leading-relaxed text-[var(--text-dim)]">
          {{ localize(perfCompare.reproduce.note) }}
        </p>
      </div>
    </div>

    <p
      class="mt-6 max-w-3xl border-t border-[var(--line)] pt-4 text-[0.72rem] leading-relaxed text-[var(--text-dim)]"
    >
      {{ localize(perfCompare.scope) }}
    </p>
  </section>
</template>