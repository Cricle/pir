<script setup lang="ts">
import { computed, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { NCard, NInput, NTag } from 'naive-ui'
import CodeBlock from '@/components/ui/CodeBlock.vue'
import {
  baseline,
  exitCodes,
  foremanExample,
  jobCommands,
  sessionFlags,
  subcommands,
  taskExample,
} from '@/data/cli'
import { useLocalized } from '@/i18n/useLocalized'

const { t } = useI18n()
const localize = useLocalized()

const term = ref('')

const rows = computed(() => {
  const needle = term.value.trim().toLowerCase()
  if (!needle) return subcommands
  // Both faces are searched: a Chinese reader can type either the command or
  // its translation and still narrow the list.
  return subcommands.filter(
    (row) =>
      row.name.toLowerCase().includes(needle) ||
      row.purpose.en.toLowerCase().includes(needle) ||
      row.purpose.zh.includes(needle),
  )
})
</script>

<template>
  <div class="shell py-14 sm:py-20">
    <header class="max-w-2xl">
      <h1
        class="text-balance font-semibold leading-tight tracking-[-0.025em]"
        style="font-size: clamp(1.9rem, 4vw, 2.9rem)"
      >
        {{ t('cli.title') }}
      </h1>
      <p class="mt-4 text-pretty leading-relaxed text-[var(--text-muted)]">{{ t('cli.lead') }}</p>
    </header>

    <div class="mt-10 grid gap-6 lg:grid-cols-2">
      <CodeBlock :code="baseline" language="bash" :label="t('cli.fourWays')" />
      <NCard size="small" embedded>
        <template #header>
          <span class="text-sm font-semibold">{{ t('cli.exitCodes') }}</span>
        </template>
        <ul class="space-y-2.5">
          <li v-for="row in exitCodes" :key="row.code" class="flex gap-3">
            <NTag
              size="small"
              :bordered="true"
              :type="row.code === '0' ? 'success' : row.code === '3' ? 'warning' : 'error'"
              class="shrink-0 font-mono"
            >
              {{ row.code }}
            </NTag>
            <span class="text-[0.82rem] leading-relaxed text-[var(--text-muted)]">{{ localize(row.meaning) }}</span>
          </li>
        </ul>
      </NCard>
    </div>

    <section class="mt-12">
      <div class="mb-4 flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
        <h2 class="text-lg font-semibold tracking-tight">{{ t('cli.subcommands') }}</h2>
        <NInput v-model:value="term" :placeholder="t('cli.filter')" clearable class="max-w-xs" />
      </div>

      <div class="scroll-x rounded-xl border border-[var(--line)]">
        <table class="w-full text-left text-sm">
          <thead>
            <tr class="border-b border-[var(--line)] text-[0.72rem] uppercase tracking-wider text-[var(--text-dim)]">
              <th class="whitespace-nowrap px-4 py-2.5 font-medium">{{ t('cli.commandCol') }}</th>
              <th class="px-4 py-2.5 font-medium">{{ t('cli.purposeCol') }}</th>
            </tr>
          </thead>
          <tbody>
            <tr
              v-for="row in rows"
              :key="row.name"
              class="border-b border-[var(--line)] last:border-0 hover:bg-[var(--card)]"
            >
              <td class="whitespace-nowrap px-4 py-2.5 font-mono text-[0.8rem] text-[var(--text)]">
                {{ row.name }}
              </td>
              <td class="px-4 py-2.5 text-[0.82rem] text-[var(--text-muted)]">{{ localize(row.purpose) }}</td>
            </tr>
          </tbody>
        </table>
      </div>

      <p class="mt-3 text-[0.72rem] text-[var(--text-dim)]">
        {{ rows.length }} / {{ subcommands.length }}
      </p>
    </section>

    <section class="mt-12 grid gap-6 lg:grid-cols-2">
      <div>
        <h2 class="mb-3 text-lg font-semibold tracking-tight">{{ t('cli.sessions') }}</h2>
        <div class="scroll-x rounded-xl border border-[var(--line)]">
          <table class="w-full text-left text-sm">
            <tbody>
              <tr
                v-for="flag in sessionFlags"
                :key="flag.flag"
                class="border-b border-[var(--line)] last:border-0"
              >
                <td class="whitespace-nowrap px-4 py-2 font-mono text-[0.78rem] text-[var(--text)]">
                  {{ flag.flag }}
                </td>
                <td class="px-4 py-2 text-[0.8rem] text-[var(--text-muted)]">{{ localize(flag.effect) }}</td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>

      <div>
        <h2 class="mb-3 text-lg font-semibold tracking-tight">{{ t('cli.jobs') }}</h2>
        <CodeBlock :code="jobCommands.join('\n')" language="bash" label="pir jobs" />
      </div>
    </section>

    <section class="mt-12 grid gap-6 lg:grid-cols-2">
      <div>
        <h2 class="mb-3 text-lg font-semibold tracking-tight">{{ t('cli.tasks') }}</h2>
        <CodeBlock :code="taskExample" language="bash" label="pir task" />
      </div>
      <div>
        <h2 class="mb-3 text-lg font-semibold tracking-tight">{{ t('cli.foreman') }}</h2>
        <CodeBlock :code="foremanExample" language="bash" label="pir foreman" />
      </div>
    </section>

    <p class="mt-10 text-sm text-[var(--text-dim)]">
      <LocalLink to="/docs/cli" class="text-[var(--color-accent)] hover:underline">
        {{ t('actions.readDocs') }} →
      </LocalLink>
    </p>
  </div>
</template>
