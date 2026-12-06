<script setup lang="ts">
import { useI18n } from 'vue-i18n'
import { highlights } from '@/data/highlights'
import { useLocalized } from '@/i18n/useLocalized'
import { useReveal } from '@/composables/useReveal'
import LocalLink from '@/components/ui/LocalLink.vue'

/**
 * The three differences that are not about the model.
 *
 * This replaces the eight-row comparison table on the landing page. A reader
 * deciding whether to try the binary needs the three claims that have no
 * upstream counterpart; the row-by-row audit belongs on Features, where someone
 * is already reading detail.
 */
const { t } = useI18n()
const localize = useLocalized()
const { revealed } = useReveal('highlights')
</script>

<template>
  <section id="why" class="shell scroll-mt-24 py-12 sm:py-14">
    <div class="mb-6 max-w-2xl">
      <p class="eyebrow">{{ t('home.whyEyebrow') }}</p>
      <h2 class="mt-2 text-lg font-semibold tracking-tight">{{ t('home.whyTitle') }}</h2>
      <p class="mt-2 text-[0.84rem] leading-relaxed text-[var(--text-muted)]">
        {{ t('home.whyLead') }}
      </p>
    </div>

    <div
      data-reveal="highlights"
      class="grid gap-3 md:grid-cols-3 reveal-stagger"
      :class="{ 'is-in': revealed }"
    >
      <article
        v-for="(item, index) in highlights"
        :key="item.id"
        class="card flex flex-col p-5"
        :style="{ '--i': index }"
      >
        <h3 class="text-[0.92rem] font-semibold text-[var(--text)]">{{ localize(item.title) }}</h3>
        <p class="mt-2 text-[0.8rem] leading-relaxed text-[var(--text-muted)]">
          {{ localize(item.body) }}
        </p>
        <LocalLink
          :to="item.href"
          class="mt-auto inline-flex min-h-9 items-center pt-3 text-[0.76rem] text-[var(--color-accent)] hover:underline"
        >
          {{ t('actions.readDocs') }} →
        </LocalLink>
      </article>
    </div>

    <p class="mt-5 text-[0.8rem]">
      <LocalLink to="/features#compare" class="text-[var(--color-accent)] hover:underline">
        {{ t('home.whyMore') }} →
      </LocalLink>
    </p>
  </section>
</template>
