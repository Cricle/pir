<script setup lang="ts">
import { computed, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { NIcon, useMessage } from 'naive-ui'
import { CheckmarkOutline, CopyOutline } from '@vicons/ionicons5'
import { useSiteInfo } from '@/composables/useSiteInfo'

const { t } = useI18n()
const message = useMessage()

/**
 * Version and protocol come from `/api/site`, which reads them from
 * `CARGO_PKG_VERSION` and `pir_protocol::PROTOCOL_VERSION`. A release therefore
 * updates this banner without anyone remembering to touch a `.vue` file.
 */
const site = useSiteInfo()
const version = computed(() => site.value.version)
const protocol = computed(() => site.value.protocol_version)

/**
 * Both scripts are served by this site itself (they live in `public/`), so the
 * command a visitor copies points at whichever host they are reading the page
 * from — localhost, a LAN address, or a deployed origin. Nothing here is
 * hard-coded to a domain, and nothing points at GitHub.
 */
const origin = window.location.origin

const installers = computed(() => [
  { id: 'sh' as const, label: 'macOS / Linux', command: `curl -fsSL ${origin}/install.sh | sh` },
  { id: 'ps' as const, label: 'Windows', command: `irm ${origin}/install.ps1 | iex` },
])

const active = ref<'sh' | 'ps'>('sh')
const copied = ref(false)
const current = computed(
  () => installers.value.find((item) => item.id === active.value) ?? installers.value[0]!,
)

async function copyCommand(): Promise<void> {
  try {
    await navigator.clipboard.writeText(current.value.command)
    copied.value = true
    message.success(t('actions.copied'))
    window.setTimeout(() => (copied.value = false), 1800)
  } catch {
    message.error(t('actions.copyFailed'))
  }
}
</script>

<template>
  <section class="relative isolate overflow-hidden pb-12 pt-12 sm:pb-16 sm:pt-20">
    <!-- Two soft radial washes: violet from the top-left, cyan lower-right.
         Purely decorative, so it is aria-hidden and pointer-events-none. -->
    <div class="pointer-events-none absolute inset-0 -z-10" aria-hidden="true">
      <div
        class="absolute -left-40 -top-56 size-[46rem] rounded-full opacity-70 blur-[120px]"
        style="background: radial-gradient(circle, var(--glow), transparent 62%)"
      />
      <div
        class="absolute -right-52 top-24 size-[38rem] rounded-full opacity-40 blur-[130px]"
        style="background: radial-gradient(circle, oklch(0.78 0.11 220 / 0.16), transparent 65%)"
      />
      <div
        class="absolute inset-0 opacity-[0.35]"
        style="
          background-image:
            linear-gradient(var(--line) 1px, transparent 1px),
            linear-gradient(90deg, var(--line) 1px, transparent 1px);
          background-size: 72px 72px;
          mask-image: radial-gradient(ellipse 80% 55% at 50% 0%, #000, transparent 78%);
        "
      />
    </div>

    <div class="shell">
      <div class="mx-auto max-w-2xl text-center">
        <p class="mb-4 font-mono text-[0.72rem] uppercase tracking-[0.16em] text-[var(--color-accent)]">
          {{ t('home.eyebrow') }} · v{{ version }} · {{ t('home.protocolShort', { protocol }) }}
        </p>

        <h1
          class="text-balance font-semibold leading-[1.1] tracking-[-0.028em]"
          style="font-size: clamp(1.9rem, 3.6vw, 2.8rem)"
        >
          {{ t('home.title') }}
        </h1>

        <p class="mx-auto mt-5 max-w-xl text-pretty leading-relaxed text-[var(--text-muted)]">
          {{ t('home.lead') }}
        </p>

        <!-- The install block: a platform toggle over one copyable command. -->
        <div class="mx-auto mt-8 max-w-lg">
          <div class="flex items-center justify-center gap-1" role="tablist" :aria-label="t('home.install')">
            <button
              v-for="installer in installers"
              :key="installer.id"
              type="button"
              role="tab"
              :aria-selected="active === installer.id"
              class="min-h-9 rounded-lg px-3 text-[0.78rem] transition-colors"
              :class="
                active === installer.id
                  ? 'bg-[var(--card-hover)] text-[var(--text)]'
                  : 'text-[var(--text-dim)] hover:text-[var(--text-muted)]'
              "
              @click="active = installer.id"
            >
              {{ installer.label }}
            </button>
          </div>

          <div
            class="mt-2 flex items-stretch overflow-hidden rounded-xl border border-[var(--line)] bg-[var(--code-bg)]"
          >
            <code class="scroll-x flex-1 px-4 py-3 text-left font-mono text-[0.8rem] text-[var(--text)]">
              <span class="select-none text-[var(--text-dim)]">$ </span>{{ current.command }}
            </code>
            <button
              type="button"
              class="flex w-12 shrink-0 items-center justify-center border-l border-[var(--line)] text-[var(--text-muted)] transition-colors hover:bg-[var(--card-hover)] hover:text-[var(--text)]"
              :aria-label="t('actions.copy')"
              @click="copyCommand"
            >
              <NIcon :component="copied ? CheckmarkOutline : CopyOutline" />
            </button>
          </div>
        </div>

        <div class="mt-5 flex flex-wrap items-center justify-center gap-x-5 gap-y-2 text-sm">
          <a href="#versus" class="text-[var(--text-muted)] transition-colors hover:text-[var(--text)]">
            {{ t('home.jumpVersus') }}
          </a>
          <span class="text-[var(--line-strong)]">·</span>
          <a href="#performance" class="text-[var(--text-muted)] transition-colors hover:text-[var(--text)]">
            {{ t('home.jumpPerf') }}
          </a>
          <span class="text-[var(--line-strong)]">·</span>
          <a href="#verify" class="text-[var(--text-muted)] transition-colors hover:text-[var(--text)]">
            {{ t('home.jumpUsage') }}
          </a>
          <span class="text-[var(--line-strong)]">·</span>
          <LocalLink to="/docs" class="text-[var(--text-muted)] hover:text-[var(--text)]">
            {{ t('actions.readDocs') }}
          </LocalLink>
          <span class="text-[var(--line-strong)]">·</span>
          <a
            href="https://github.com/Cricle/pir"
            target="_blank"
            rel="noreferrer"
            class="text-[var(--text-muted)] hover:text-[var(--text)]"
          >
            {{ t('actions.viewSource') }}
          </a>
        </div>

        <!-- One line under the fold: after installing, the next thing to type.
             The stat strip that used to sit here counted things the reader had
             no use for yet. -->
        <p class="mt-8 font-mono text-[0.76rem] text-[var(--text-dim)]">
          {{ t('home.firstRun') }}
          <code class="rounded bg-[var(--code-bg)] px-1.5 py-0.5 text-[var(--text-muted)]">pir</code>
        </p>
      </div>
    </div>
  </section>
</template>
