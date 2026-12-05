<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { NButton, NIcon, useMessage } from 'naive-ui'
import { useStorage } from '@vueuse/core'
import { CheckmarkOutline, CopyOutline } from '@vicons/ionicons5'
import { highlight } from '@/composables/useShiki'

const props = withDefaults(
  defineProps<{
    code: string
    language?: string
    /** Show a copy button. Off for inline snippets. */
    copyable?: boolean
    label?: string
  }>(),
  { language: 'bash', copyable: true, label: '' },
)

const { t } = useI18n()
const message = useMessage()

// Follows the app theme automatically, so a theme switch re-highlights without
// every caller having to thread a prop through.
const dark = useStorage<boolean>('pir-site-dark', true)

const html = ref('')
const copied = ref(false)
let timer: number | undefined

const rendered = computed(() => html.value.length > 0)

async function paint(): Promise<void> {
  try {
    html.value = await highlight(props.code, props.language, dark.value)
  } catch {
    html.value = ''
  }
}

onMounted(() => {
  void paint()
})

watch([() => props.code, () => props.language, dark], () => {
  void paint()
})

onBeforeUnmount(() => {
  if (timer) window.clearTimeout(timer)
})

async function copy(): Promise<void> {
  try {
    await navigator.clipboard.writeText(props.code)
    copied.value = true
    message.success(t('actions.copied'))
    timer = window.setTimeout(() => (copied.value = false), 1800)
  } catch {
    message.error(t('actions.copyFailed'))
  }
}
</script>

<template>
  <figure class="code-block group relative overflow-hidden rounded-xl border border-[var(--line)] bg-[var(--card)] transition-colors duration-200 hover:border-[var(--line-strong)]">
    <figcaption
      v-if="label"
      class="flex items-center justify-between gap-3 border-b border-[var(--line)] px-3.5 py-2"
    >
      <span class="font-mono text-[0.72rem] uppercase tracking-[0.12em] text-[var(--text-dim)]">
        {{ label }}
      </span>
      <NButton
        v-if="copyable"
        text
        size="tiny"
        :aria-label="t('actions.copy')"
        @click="copy"
      >
        <template #icon>
          <NIcon :component="copied ? CheckmarkOutline : CopyOutline" />
        </template>
      </NButton>
    </figcaption>

    <div v-if="rendered" class="code-scroll" v-html="html" />
    <pre v-else class="code-scroll"><code>{{ code }}</code></pre>

    <NButton
      v-if="copyable && !label"
      class="absolute right-2 top-2 opacity-0 transition-opacity duration-200 group-hover:opacity-100 group-focus-within:opacity-100"
      size="tiny"
      secondary
      :aria-label="t('actions.copy')"
      @click="copy"
    >
      <template #icon>
        <NIcon :component="copied ? CheckmarkOutline : CopyOutline" />
      </template>
    </NButton>
  </figure>
</template>

<style scoped>
.code-scroll {
  overflow-x: auto;
  overscroll-behavior-x: contain;
  font-size: 0.825rem;
  line-height: 1.62;
}

.code-scroll :deep(pre) {
  margin: 0;
  padding: 0.95rem 1.05rem;
  background: transparent !important;
  font-family: var(--font-mono);
}

.code-scroll :deep(code) {
  font-family: var(--font-mono);
}

pre.code-scroll {
  padding: 0.95rem 1.05rem;
  font-family: var(--font-mono);
  color: var(--text);
}
</style>
