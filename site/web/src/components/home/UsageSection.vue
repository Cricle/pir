<script setup lang="ts">
import { useI18n } from 'vue-i18n'
import { useReveal } from '@/composables/useReveal'
import { useSiteInfo } from '@/composables/useSiteInfo'

/**
 * How you actually use it: three sessions, each a real command and its real
 * transcript.
 *
 * This replaced a feature grid, a pillar grid and a stats strip that together
 * said what the project *is*. A reader arriving here wants to know what to
 * type, so the page opens with commands. Every command string is identical in
 * both locales — only the labels translate.
 */
const { t } = useI18n()
const { revealed } = useReveal('usage')
const site = useSiteInfo()

interface Scenario {
  id: string
  cmd: string
  out: string[]
  /** Last line of the transcript, when it is not the VERIFIED verdict. */
  tail?: string
}

/**
 * Transcribed from `docs/cli.md` and `docs/verification-floor.md`. Each block
 * shows what the mode actually prints, because "use it in a script" is a claim
 * and a one-line answer is the evidence.
 */
const scenarios: Scenario[] = [
  {
    id: 'interactive',
    cmd: 'pir',
    out: [],
    tail: '/help for commands · shift+enter for a new line',
  },
  {
    id: 'once',
    cmd: 'pir -p "add a --dry-run flag to the export command"',
    out: [],
    tail: 'added --dry-run to the export command; 3 files changed, 41 insertions(+)',
  },
  {
    id: 'checked',
    cmd: 'pir -p "fix the duration parser" --check "cargo test duration"',
    out: [
      'reading src/parse/duration.rs',
      'edit  src/parse/duration.rs  +18 −4',
      'bash  cargo test duration          exit 1',
      'edit  src/parse/duration.rs  +6 −2',
      'bash  cargo test duration          exit 0',
    ],
  },
]
</script>

<template>
  <section id="usage" class="shell scroll-mt-24 py-16 sm:py-20">
    <div class="mb-8 max-w-2xl">
      <p class="eyebrow">{{ t('home.usageEyebrow') }}</p>
      <h2
        class="mt-3 text-balance font-semibold leading-tight tracking-[-0.02em]"
        style="font-size: clamp(1.3rem, 2.2vw, 1.8rem)"
      >
        {{ t('home.usageTitle') }}
      </h2>
      <p class="mt-3 text-pretty text-sm leading-relaxed text-[var(--text-muted)]">
        {{ t('home.usageLead') }}
      </p>
    </div>

    <div
      data-reveal="usage"
      class="grid gap-4 lg:grid-cols-3 reveal-stagger"
      :class="{ 'is-in': revealed }"
    >
      <article
        v-for="(scenario, index) in scenarios"
        :key="scenario.id"
        class="card flex flex-col p-5"
        :style="{ '--i': index }"
      >
        <h3 class="text-[0.95rem] font-semibold leading-snug text-[var(--text)]">
          {{ t(`home.use_${scenario.id}_title`) }}
        </h3>
        <p class="mt-1.5 text-[0.8rem] leading-relaxed text-[var(--text-dim)]">
          {{ t(`home.use_${scenario.id}_body`) }}
        </p>

        <!-- The command wraps instead of scrolling: a horizontal bar inside a
             280px card hides the half of the command that names the flag. -->
        <div class="mt-4 rounded-lg border border-[var(--line)] bg-[var(--code-bg)] px-3 py-2.5">
          <code class="block break-words font-mono text-[0.74rem] leading-relaxed text-[var(--text)]">
            <span class="select-none text-[var(--text-dim)]">$ </span>{{ scenario.cmd }}
          </code>
        </div>

        <div v-if="scenario.out.length" class="mt-2 space-y-0.5 font-mono text-[0.7rem] leading-relaxed">
          <p v-for="line in scenario.out" :key="line" class="break-words text-[var(--text-dim)]">
            {{ line }}
          </p>
          <p class="break-words text-[var(--color-success)]">
            {{ t('home.use_checked_verdict') }}
          </p>
        </div>

        <!-- The one thing the first two modes print, so all three cards carry
             the same amount of evidence. -->
        <p
          v-else-if="scenario.tail"
          class="mt-2 break-words font-mono text-[0.7rem] leading-relaxed text-[var(--text-dim)]"
        >
          {{ scenario.tail }}
        </p>

        <p
          class="mt-auto border-t border-[var(--line)] pt-3 text-[0.72rem] leading-relaxed text-[var(--text-dim)]"
        >
          {{ t(`home.use_${scenario.id}_note`) }}
        </p>
      </article>
    </div>

    <p class="mt-6 text-[0.82rem]" v-if="site">
      <LocalLink to="/docs/cli" class="text-[var(--color-accent)] hover:underline">
        {{ t('home.usageAllCommands') }} →
      </LocalLink>
    </p>
  </section>
</template>
