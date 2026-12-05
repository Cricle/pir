<script setup lang="ts">
import { nextTick, onMounted, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { NAlert, NSkeleton } from 'naive-ui'
import type { DocPage } from '@/types/doc'
import { highlightWithin } from '@/composables/useShiki'

const props = defineProps<{ page: DocPage | null; dark: boolean; error: string | null }>()
const { t } = useI18n()

const body = ref<HTMLElement | null>(null)

/**
 * Wrap the wide tables the markdown renderer emits so they scroll inside their
 * own box rather than stretching the article (and therefore the page) on a
 * phone. Done after mount because the HTML comes from the server.
 */
async function decorate(): Promise<void> {
  await nextTick()
  const root = body.value
  if (!root) return
  for (const table of Array.from(root.querySelectorAll('table'))) {
    if (table.parentElement?.classList.contains('table-wrap')) continue
    const wrap = document.createElement('div')
    wrap.className = 'table-wrap'
    table.replaceWith(wrap)
    wrap.append(table)
  }
  await highlightWithin(root, props.dark)
}

onMounted(decorate)
watch(() => props.page?.slug, decorate)
watch(() => props.dark, decorate)
</script>

<template>
  <article class="min-w-0">
    <NAlert v-if="error" type="error" :bordered="false" class="mb-6">
      {{ error }}
    </NAlert>

    <template v-if="page">
      <header class="mb-6 border-b border-[var(--line)] pb-5">
        <p class="eyebrow mb-2">{{ page.slug }}</p>
        <h1
          class="text-balance font-semibold leading-tight tracking-[-0.02em]"
          style="font-size: clamp(1.6rem, 3vw, 2.25rem)"
        >
          {{ page.title }}
        </h1>
        <p v-if="page.updated_at" class="mt-2 font-mono text-[0.7rem] text-[var(--text-dim)]">
          {{ t('docs.updated') }}
          {{ new Date(page.updated_at).toLocaleDateString() }}
        </p>
      </header>

      <!-- eslint-disable-next-line vue/no-v-html -- server-rendered, trusted markdown -->
      <div ref="body" class="doc-body" v-html="page.html" />
    </template>

    <div v-else class="space-y-3">
      <NSkeleton text :repeat="3" />
      <NSkeleton text style="width: 60%" />
      <NSkeleton text :repeat="6" />
    </div>
  </article>
</template>
