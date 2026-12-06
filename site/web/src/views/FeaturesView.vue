<script setup lang="ts">
import { useI18n } from 'vue-i18n'
import { NCard, NTag } from 'naive-ui'
import { featureGroups } from '@/data/features'
import { useLocalized } from '@/i18n/useLocalized'
import { fillSiteFacts, useSiteInfo } from '@/composables/useSiteInfo'
import CompareTable from '@/components/home/CompareTable.vue'
import PerformanceSection from '@/components/home/PerformanceSection.vue'
import ABMatrix from '@/components/home/ABMatrix.vue'

const { t } = useI18n()
const localize = useLocalized()
const site = useSiteInfo()

/** Fill `{providers}` / `{models}` from the live catalog counts. */
const text = (value: { en: string; zh: string }): string =>
  fillSiteFacts(localize(value), site.value)
</script>

<template>
  <div class="shell py-14 sm:py-20">
    <header class="max-w-2xl">
      <h1
        class="text-balance font-semibold leading-tight tracking-[-0.025em]"
        style="font-size: clamp(1.9rem, 4vw, 2.9rem)"
      >
        {{ t('features.title') }}
      </h1>
      <p class="mt-4 text-pretty leading-relaxed text-[var(--text-muted)]">{{ t('features.lead') }}</p>
    </header>

    <div class="mt-12 space-y-14">
      <section v-for="group in featureGroups" :id="group.id" :key="group.id">
        <div class="mb-5 flex flex-col gap-1 border-b border-[var(--line)] pb-3 md:flex-row md:items-baseline md:justify-between">
          <h2 class="text-lg font-semibold tracking-tight">{{ localize(group.title) }}</h2>
          <p class="max-w-xl text-[0.82rem] text-[var(--text-dim)]">{{ localize(group.lead) }}</p>
        </div>

        <div class="grid gap-4 sm:grid-cols-2 xl:grid-cols-3">
          <NCard v-for="item in group.items" :key="item.title.en" size="small" embedded>
            <h3 class="text-sm font-semibold text-[var(--text)]">{{ text(item.title) }}</h3>
            <p class="mt-2 text-[0.82rem] leading-relaxed text-[var(--text-muted)]">
              {{ localize(item.body) }}
            </p>
            <div class="mt-3 flex flex-wrap gap-1">
              <NTag v-for="fact in item.facts" :key="fact" size="tiny" :bordered="true" class="font-mono">
                {{ text({ en: fact, zh: fact }) }}
              </NTag>
            </div>
            <LocalLink
              v-if="item.href"
              :to="item.href"
              class="mt-3 inline-flex min-h-9 items-center text-[0.8rem] text-[var(--color-accent)] hover:underline"
            >
              {{ t('actions.readDocs') }} →
            </LocalLink>
          </NCard>
        </div>
      </section>
    </div>

    <!-- The full row-by-row comparison and the measurements are reference
         material; the landing page carries a six-row strip and links here. -->
    <div class="mt-16 border-t border-[var(--line)]">
      <CompareTable />
      <PerformanceSection />
      <ABMatrix />
    </div>
  </div>
</template>
