<script setup lang="ts">
import { useI18n } from 'vue-i18n'
import { useReveal } from '@/composables/useReveal'

/**
 * The verification floor, drawn as the loop it actually is.
 *
 * This was three bullet points and it did not land: the product's whole claim
 * is a control flow — declare a command, mutate, run it, read the exit code —
 * and a list of rules cannot show that the third step is what invalidates a
 * claim made in the second one. Four nodes on a rail plus an outcome table
 * states the same facts in one glance.
 *
 * No SVG and no charting library: the rail is a border, the nodes are the
 * grid. Everything here reduces to layout, which keeps it crisp at any zoom
 * and readable when the stylesheet is all a crawler gets.
 */
const { t } = useI18n()
const { revealed } = useReveal('verify-flow')

const steps = [
  { key: 'declare', marker: '--check', tone: 'accent' },
  { key: 'edit', marker: 'edit', tone: 'muted' },
  { key: 'run', marker: 'sh', tone: 'muted' },
  { key: 'verdict', marker: 'exit', tone: 'success' },
] as const

const outcomes = [
  { code: '0', tone: 'success', key: 'verified' },
  { code: '3', tone: 'warning', key: 'unverified' },
  { code: '1', tone: 'danger', key: 'broken' },
] as const
</script>

<template>
  <section
    id="verify"
    class="scroll-mt-24 border-y border-[var(--line)] bg-[var(--card)] py-14 sm:py-20"
  >
    <div class="shell">
      <div class="max-w-2xl">
        <p class="eyebrow">{{ t('home.flowEyebrow') }}</p>
        <h2
          class="mt-3 text-balance font-semibold leading-tight tracking-[-0.025em]"
          style="font-size: clamp(1.6rem, 3vw, 2.2rem)"
        >
          {{ t('home.flowTitle') }}
        </h2>
        <p class="mt-3 text-pretty text-[0.95rem] leading-relaxed text-[var(--text-muted)]">
          {{ t('home.flowLead') }}
        </p>
      </div>

      <!-- The rail: a connector between adjacent cards, drawn per node so it
           lines up with the number badge instead of guessing at a percentage. -->
      <div data-reveal="verify-flow" class="mt-9 reveal" :class="{ 'is-in': revealed }">
        <ol class="grid gap-3 sm:grid-cols-4 sm:gap-5">
          <li v-for="(step, index) in steps" :key="step.key" class="relative">
            <!-- Drawn into the gutter, not under the card: the card has an
                 opaque background and would hide it. The colour steps from the
                 accent (you author the contract) to success (the machine
                 answers), so the direction of travel is visible. Zero-height on
                 narrow screens, where the cards stack and the connector turns
                 into a vertical tick between them. -->
            <span
              v-if="index < steps.length - 1"
              class="absolute -bottom-3 left-1/2 flex h-3 w-px flex-col items-center sm:-right-5 sm:bottom-auto sm:left-auto sm:top-[2.05rem] sm:h-auto sm:w-5 sm:flex-row"
              aria-hidden="true"
            >
              <span
                class="w-px flex-1 sm:h-px sm:w-3.5 sm:flex-none"
                :class="index === 0 ? 'bg-[var(--color-accent)]/70' : 'bg-[var(--text-dim)]/50'"
              />
              <span
                class="size-1.5 rotate-45 border-b border-r sm:rotate-45 sm:border-b-0 sm:border-t"
                :class="
                  index === steps.length - 2
                    ? 'border-[var(--color-success)]/80'
                    : 'border-[var(--text-dim)]/60'
                "
              />
            </span>
            <div class="card h-full p-4">
              <div class="flex items-center gap-2">
                <span
                  class="grid size-6 shrink-0 place-items-center rounded-full border font-mono text-[0.68rem] tabular-nums"
                  :class="
                    step.tone === 'accent'
                      ? 'border-[var(--color-accent)]/60 bg-[var(--color-accent-soft)] text-[var(--color-accent)]'
                      : step.tone === 'success'
                        ? 'border-[var(--color-success)]/60 bg-[var(--color-success)]/15 text-[var(--color-success)]'
                        : 'border-[var(--line-strong)] bg-[var(--code-bg)] text-[var(--text-muted)]'
                  "
                >
                  {{ index + 1 }}
                </span>
                <code class="font-mono text-[0.68rem] text-[var(--text-dim)]">{{ step.marker }}</code>
              </div>

              <p class="mt-3 text-[0.88rem] font-semibold leading-snug text-[var(--text)]">
                {{ t(`home.flowStep_${step.key}`) }}
              </p>
              <p class="mt-1 text-[0.78rem] leading-relaxed text-[var(--text-dim)]">
                {{ t(`home.flowHint_${step.key}`) }}
              </p>
            </div>
          </li>
        </ol>
      </div>

      <!-- The three exit codes, as the only thing a caller has to branch on. -->
      <dl class="mt-4 grid gap-3 sm:grid-cols-3">
        <div
          v-for="outcome in outcomes"
          :key="outcome.code"
          class="flex items-center gap-3 rounded-xl border px-4 py-3"
          :class="
            outcome.tone === 'success'
              ? 'border-[var(--color-success)]/30 bg-[var(--color-success)]/[0.06]'
              : outcome.tone === 'warning'
                ? 'border-[var(--color-warning)]/30 bg-[var(--color-warning)]/[0.06]'
                : 'border-[var(--line)]'
          "
        >
          <dt
            class="font-mono text-2xl tabular-nums"
            :class="
              outcome.tone === 'success'
                ? 'text-[var(--color-success)]'
                : outcome.tone === 'warning'
                  ? 'text-[var(--color-warning)]'
                  : 'text-[var(--text-dim)]'
            "
          >
            {{ outcome.code }}
          </dt>
          <dd class="text-[0.8rem] leading-snug">
            <span class="block font-medium text-[var(--text)]">
              {{ t(`home.flowOutcome_${outcome.key}`) }}
            </span>
            <span class="block text-[0.72rem] text-[var(--text-dim)]">
              {{ t(`home.flowOutcomeHint_${outcome.key}`) }}
            </span>
          </dd>
        </div>
      </dl>

      <p class="mt-4 max-w-3xl text-[0.78rem] leading-relaxed text-[var(--text-dim)]">
        {{ t('home.flowExitNote') }}
        <LocalLink to="/docs/foreman" class="text-[var(--color-accent)] hover:underline">
          {{ t('actions.readDocs') }} →
        </LocalLink>
      </p>
    </div>
  </section>
</template>
