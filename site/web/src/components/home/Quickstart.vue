<script setup lang="ts">
import { useI18n } from 'vue-i18n'
import { useReveal } from '@/composables/useReveal'
import LocalLink from '@/components/ui/LocalLink.vue'

/**
 * Three commands, one line each.
 *
 * The full transcripts belong in the docs; on the landing page the reader only
 * needs to see that there are three modes and what each one is for. Cards with
 * output blocks made this section compete with the verification mechanism for
 * attention, which is the one thing the page is trying to make stick.
 */
const { t } = useI18n()
const { revealed } = useReveal('quickstart')

const commands = [
  { id: 'tui', cmd: 'pir' },
  { id: 'once', cmd: 'pir -p "add a --dry-run flag to the export command"' },
  { id: 'checked', cmd: 'pir -p "fix the duration parser" --check "cargo test duration"' },
]
</script>

<template>
  <section id="quickstart" class="shell scroll-mt-24 py-12 sm:py-14">
    <div class="mb-6 flex flex-col gap-2 sm:flex-row sm:items-baseline sm:justify-between">
      <div>
        <p class="eyebrow">{{ t('home.quickEyebrow') }}</p>
        <h2 class="mt-2 text-lg font-semibold tracking-tight">{{ t('home.quickTitle') }}</h2>
      </div>
      <LocalLink to="/cli" class="text-[0.82rem] text-[var(--color-accent)] hover:underline">
        {{ t('home.usageAllCommands') }} →
      </LocalLink>
    </div>

    <div
      data-reveal="quickstart"
      class="grid gap-3 sm:grid-cols-3 reveal-stagger"
      :class="{ 'is-in': revealed }"
    >
      <div
        v-for="(command, index) in commands"
        :key="command.id"
        class="rounded-xl border border-[var(--line)] bg-[var(--card)] p-4"
        :style="{ '--i': index }"
      >
        <p class="text-[0.8rem] font-semibold text-[var(--text)]">
          {{ t(`home.quick_${command.id}_label`) }}
        </p>
        <code
          class="mt-2 block break-words rounded-lg bg-[var(--code-bg)] px-2.5 py-2 font-mono text-[0.72rem] leading-relaxed text-[var(--text)]"
        >
          <span class="select-none text-[var(--text-dim)]">$ </span>{{ command.cmd }}
        </code>
        <p class="mt-2 text-[0.74rem] leading-relaxed text-[var(--text-dim)]">
          {{ t(`home.quick_${command.id}_note`) }}
        </p>
      </div>
    </div>
  </section>
</template>
