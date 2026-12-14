<script setup lang="ts">
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { NCard, NTag } from 'naive-ui'
import CodeBlock from '@/components/ui/CodeBlock.vue'
import { examples, sdkSamples, sizeTable } from '@/data/examples'
import { useLocalized } from '@/i18n/useLocalized'
import { useSiteInfo } from '@/composables/useSiteInfo'

const { t } = useI18n()
const localize = useLocalized()
const site = useSiteInfo()

/**
 * The version in the copy-paste snippet is the one the site is serving, so a
 * reader never pins a version that has already been released past.
 */
const dependency = computed(
  () => `[dependencies]
# Package name \`pir-sdk\`; the library is still imported as \`pir\`.
pir-sdk = { version = "${site.value.version}", default-features = false, features = [
    "sdk", "sdk-testkit",
    # Add only what you use:
    # "session", "skills", "tools", "subagent", "extensions",
    # "provider-openai", "provider-anthropic", "grep-find", "image-tools",
] }
serde_json = "1"
tokio = { version = "1", features = ["rt-multi-thread", "macros", "sync", "time"] }`,
)
</script>

<template>
  <div class="shell py-14 sm:py-20">
    <header class="max-w-2xl">
      <h1
        class="text-balance font-semibold leading-tight tracking-[-0.025em]"
        style="font-size: clamp(1.9rem, 4vw, 2.9rem)"
      >
        {{ t('sdk.title') }}
      </h1>
      <p class="mt-4 text-pretty leading-relaxed text-[var(--text-muted)]">{{ t('sdk.lead') }}</p>
    </header>

    <div class="mt-10 grid gap-8 lg:grid-cols-[1fr_1fr] lg:items-start">
      <div>
        <h2 class="mb-3 text-lg font-semibold tracking-tight">{{ t('sdk.quickstart') }}</h2>
        <CodeBlock :code="dependency" language="toml" label="Cargo.toml" />
      </div>
      <NCard size="small" embedded>
        <template #header>
          <span class="text-sm font-semibold">{{ t('sdk.size') }}</span>
        </template>
        <table class="w-full text-left text-sm">
          <tbody>
            <tr
              v-for="row in sizeTable"
              :key="row.features"
              class="border-b border-[var(--line)] last:border-0"
            >
              <td class="py-2 pr-3 font-mono text-[0.76rem] text-[var(--text-muted)]">{{ row.features }}</td>
              <td class="py-2 text-right font-mono text-[0.76rem] text-[var(--text)]">{{ row.size }}</td>
            </tr>
          </tbody>
        </table>
        <p class="mt-3 text-[0.7rem] text-[var(--text-dim)]">{{ t('sizes.footnote') }}</p>
      </NCard>
    </div>

    <section class="mt-14 space-y-10">
      <div v-for="sample in sdkSamples" :key="sample.id">
        <h2 class="text-lg font-semibold tracking-tight">{{ localize(sample.title) }}</h2>
        <p class="mt-2 max-w-3xl text-sm leading-relaxed text-[var(--text-muted)]">{{ localize(sample.body) }}</p>
        <div class="mt-4">
          <CodeBlock :code="sample.code" :language="sample.language" :label="sample.id" />
        </div>
        <p v-if="sample.command" class="mt-2.5 font-mono text-[0.72rem] text-[var(--text-dim)]">
          $ {{ sample.command }}
        </p>
      </div>
    </section>

    <section class="mt-14">
      <h2 class="text-lg font-semibold tracking-tight">{{ t('sdk.examples') }}</h2>
      <p class="mt-2 text-sm text-[var(--text-muted)]">{{ t('sdk.examplesLead') }}</p>

      <div class="mt-5 scroll-x rounded-xl border border-[var(--line)]">
        <table class="w-full text-left text-sm">
          <thead>
            <tr class="border-b border-[var(--line)] text-[0.72rem] uppercase tracking-wider text-[var(--text-dim)]">
              <th class="whitespace-nowrap px-4 py-2.5 font-medium">{{ t('sdk.exampleCol') }}</th>
              <th class="px-4 py-2.5 font-medium">{{ t('sdk.demonstratesCol') }}</th>
              <th class="whitespace-nowrap px-4 py-2.5 font-medium">{{ t('sdk.featuresCol') }}</th>
            </tr>
          </thead>
          <tbody>
            <tr
              v-for="example in examples"
              :key="example.name"
              class="border-b border-[var(--line)] last:border-0 hover:bg-[var(--card)]"
            >
              <td class="whitespace-nowrap px-4 py-2.5 font-mono text-[0.78rem] text-[var(--text)]">
                {{ example.name }}
              </td>
              <td class="px-4 py-2.5 text-[0.8rem] text-[var(--text-muted)]">{{ localize(example.demonstrates) }}</td>
              <td class="whitespace-nowrap px-4 py-2.5">
                <NTag size="tiny" :bordered="true" class="font-mono">{{ example.features }}</NTag>
              </td>
            </tr>
          </tbody>
        </table>
      </div>

      <p class="mt-3 font-mono text-[0.72rem] text-[var(--text-dim)]">
        $ cargo run --example mini_coding --no-default-features --features "sdk,sdk-testkit,tools"
      </p>

      <p class="mt-6 text-sm text-[var(--text-dim)]">
        <LocalLink to="/docs/sdk" class="text-[var(--color-accent)] hover:underline">
          {{ t('actions.readDocs') }} →
        </LocalLink>
      </p>
    </section>
  </div>
</template>
