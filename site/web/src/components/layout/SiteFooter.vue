<script setup lang="ts">
import { useI18n } from 'vue-i18n'
import { NButton, NIcon } from 'naive-ui'
import { LogoGithub, BookOutline, CubeOutline } from '@vicons/ionicons5'
import { useSiteInfo } from '@/composables/useSiteInfo'

const { t } = useI18n()
const year = new Date().getFullYear()
const site = useSiteInfo()
</script>

<template>
  <footer class="hairline mt-24 pb-[env(safe-area-inset-bottom)]">
    <div class="shell flex flex-col gap-8 py-12 md:flex-row md:justify-between">
      <div class="max-w-sm">
        <div class="flex items-center gap-2">
          <span class="font-mono text-sm font-semibold">pir</span>
          <span class="pill">v{{ site.version }}</span>
        </div>
        <p class="mt-3 text-sm leading-relaxed text-[var(--text-dim)]">
          {{ t('footer.built') }}
        </p>
        <p class="mt-3 font-mono text-xs text-[var(--text-dim)]">
          {{ t('footer.license') }} · {{ t('footer.protocol', { version: site.protocol_version }) }}
        </p>
      </div>

      <div class="grid grid-cols-2 gap-8 text-sm sm:gap-16">
        <div>
          <p class="eyebrow mb-3">{{ t('footer.links') }}</p>
          <ul class="space-y-2">
            <li>
              <a
                class="inline-flex min-h-9 items-center gap-2 text-[var(--text-muted)] hover:text-[var(--text)]"
                href="https://github.com/Cricle/pir"
                target="_blank"
                rel="noreferrer"
              >
                <NIcon :component="LogoGithub" /> GitHub
              </a>
            </li>
            <li>
              <a
                class="inline-flex min-h-9 items-center gap-2 text-[var(--text-muted)] hover:text-[var(--text)]"
                href="https://docs.rs/pir-sdk"
                target="_blank"
                rel="noreferrer"
              >
                <NIcon :component="BookOutline" /> docs.rs
              </a>
            </li>
            <li>
              <a
                class="inline-flex min-h-9 items-center gap-2 text-[var(--text-muted)] hover:text-[var(--text)]"
                href="https://crates.io/crates/pir-sdk"
                target="_blank"
                rel="noreferrer"
              >
                <NIcon :component="CubeOutline" /> crates.io
              </a>
            </li>
          </ul>
        </div>
        <div>
          <p class="eyebrow mb-3">{{ t('nav.docs') }}</p>
          <ul class="space-y-2">
            <li>
              <LocalLink class="inline-flex min-h-9 items-center text-[var(--text-muted)] hover:text-[var(--text)]" to="/docs/cli">
                CLI reference
              </LocalLink>
            </li>
            <li>
              <LocalLink class="inline-flex min-h-9 items-center text-[var(--text-muted)] hover:text-[var(--text)]" to="/docs/verification-floor">
                Verification floor
              </LocalLink>
            </li>
            <li>
              <LocalLink class="inline-flex min-h-9 items-center text-[var(--text-muted)] hover:text-[var(--text)]" to="/sdk">
                SDK
              </LocalLink>
            </li>
          </ul>
        </div>
      </div>
    </div>
    <div class="shell flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line)] py-5 text-xs text-[var(--text-dim)]">
      <span>© {{ year }} Earendil Works</span>
      <NButton text tag="a" href="https://github.com/Cricle/pir" target="_blank" rel="noreferrer">
        {{ t('actions.viewSource') }}
      </NButton>
    </div>
  </footer>
</template>
