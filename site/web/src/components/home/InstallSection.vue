<script setup lang="ts">
import { useI18n } from 'vue-i18n'
import { NTag } from 'naive-ui'
import { releaseTargets } from '@/data/providers'

/**
 * The fallbacks, in one compact block at the foot of the page.
 *
 * This used to be a full section titled "One binary, four platforms" with a
 * `cargo build --release` snippet and a two-column layout — a build guide. The
 * page is about using the binary, and the install command is already above the
 * fold; a reader who scrolled here wants the archive names or the embedding
 * crate, not instructions for compiling from source.
 */
const { t } = useI18n()
</script>

<template>
  <section id="install" class="shell scroll-mt-24 border-t border-[var(--line)] py-12">
    <div class="grid gap-8 lg:grid-cols-[1.15fr_1fr]">
      <div>
        <p class="eyebrow">{{ t('home.archiveEyebrow') }}</p>
        <p class="mt-2 text-[0.82rem] leading-relaxed text-[var(--text-muted)]">
          {{ t('home.archiveBody') }}
        </p>

        <ul class="mt-4 grid gap-1.5 sm:grid-cols-2">
          <li
            v-for="target in releaseTargets"
            :key="target.artifact"
            class="flex flex-col gap-0.5 rounded-lg border border-[var(--line)] px-3 py-2"
          >
            <span class="text-[0.78rem] text-[var(--text)]">{{ target.label }}</span>
            <code class="break-all font-mono text-[0.66rem] text-[var(--text-dim)]">
              {{ target.artifact }}
            </code>
          </li>
        </ul>
      </div>

      <div class="lg:border-l lg:border-[var(--line)] lg:pl-8">
        <p class="eyebrow">{{ t('home.embedEyebrow') }}</p>
        <p class="mt-2 text-[0.82rem] leading-relaxed text-[var(--text-muted)]">
          {{ t('home.embedBody1') }}
          <code class="font-mono text-[0.9em]">pir-sdk</code>
          {{ t('home.embedBody2') }}
        </p>
        <LocalLink
          to="/sdk"
          class="mt-3 inline-flex min-h-9 items-center text-[0.82rem] text-[var(--color-accent)] hover:underline"
        >
          {{ t('nav.sdk') }} →
        </LocalLink>

        <div class="mt-5 flex flex-wrap gap-1.5">
          <NTag size="tiny" :bordered="true" class="font-mono">MSRV 1.97</NTag>
          <NTag size="tiny" :bordered="true" class="font-mono">MIT OR Apache-2.0</NTag>
        </div>
      </div>
    </div>
  </section>
</template>
