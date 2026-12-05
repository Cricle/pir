<script setup lang="ts">
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { subcommands } from '@/data/cli'
import { useLocalized } from '@/i18n/useLocalized'
import { useReveal } from '@/composables/useReveal'

/**
 * The rest of the command surface, at a glance.
 *
 * Four of these get a card above; this is the reference list for the ones that
 * do not. It is a table, not cards, because a reader scanning for `jobs` wants
 * a row they can find in one pass, not a paragraph.
 */
const { t } = useI18n()
const localize = useLocalized()
const { revealed } = useReveal('commands')

/** `print` and `task` already have cards above; keep this list about the rest. */
const featured = new Set(['print', 'task'])
const rest = computed(() => subcommands.filter((row) => !featured.has(row.name)))
</script>

<template>
  <section class="shell py-14 sm:py-16">
    <div class="mb-6 flex flex-col gap-2 sm:flex-row sm:items-baseline sm:justify-between">
      <h2 class="text-lg font-semibold tracking-tight">{{ t('home.commandsTitle') }}</h2>
      <LocalLink to="/docs/cli" class="text-[0.82rem] text-[var(--color-accent)] hover:underline">
        {{ t('home.usageAllCommands') }} →
      </LocalLink>
    </div>

    <div
      data-reveal="commands"
      class="scroll-x rounded-xl border border-[var(--line)] reveal"
      :class="{ 'is-in': revealed }"
    >
      <table class="w-full min-w-[34rem] text-left text-sm">
        <thead>
          <tr
            class="border-b border-[var(--line)] text-[0.68rem] uppercase tracking-[0.08em] text-[var(--text-dim)]"
          >
            <th class="w-[26%] px-4 py-2.5 font-medium">{{ t('home.commandsCol') }}</th>
            <th class="px-4 py-2.5 font-medium">{{ t('home.commandsPurpose') }}</th>
          </tr>
        </thead>
        <tbody>
          <tr
            v-for="row in rest"
            :key="row.name"
            class="border-b border-[var(--line)] last:border-0"
          >
            <td class="px-4 py-2.5">
              <code class="font-mono text-[0.78rem] text-[var(--text)]">{{ row.name }}</code>
            </td>
            <td class="px-4 py-2.5 text-[0.8rem] leading-snug text-[var(--text-muted)]">
              {{ localize(row.purpose) }}
            </td>
          </tr>
        </tbody>
      </table>
    </div>
  </section>
</template>
