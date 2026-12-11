<script setup lang="ts">
import { computed, onMounted, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { NAlert, NInput, NSkeleton, NTag } from 'naive-ui'
import { fetchDocList } from '@/api/client'
import { useApiLang } from '@/composables/useDocSearch'
import { useReveal } from '@/composables/useReveal'
import type { DocMeta } from '@/types/doc'
import { groupLabel } from '@/types/doc'

const { t, locale } = useI18n()
const lang = useApiLang()
const { revealed: listIn } = useReveal('doc-index')

const docs = ref<DocMeta[]>([])
const loading = ref(true)
const error = ref<string | null>(null)
const term = ref('')

async function load(): Promise<void> {
  loading.value = true
  error.value = null
  try {
    docs.value = await fetchDocList(lang.value)
  } catch {
    error.value = t('errors.offlineHint')
  } finally {
    loading.value = false
  }
}

onMounted(load)

// The index is per-language: `docs/zh/README.md` groups and titles differ from
// the English tree, so a locale switch refetches rather than re-labelling.
watch(lang, load)

const groups = computed(() => {
  const needle = term.value.trim().toLowerCase()
  const matches = needle
    ? docs.value.filter(
        (doc) =>
          doc.title.toLowerCase().includes(needle) ||
          doc.summary.toLowerCase().includes(needle) ||
          doc.slug.includes(needle),
      )
    : docs.value

  const order: string[] = []
  const buckets = new Map<string, DocMeta[]>()
  for (const doc of matches) {
    if (!buckets.has(doc.group)) {
      buckets.set(doc.group, [])
      order.push(doc.group)
    }
    buckets.get(doc.group)?.push(doc)
  }
  return order.map((group) => ({ group, docs: buckets.get(group) ?? [] }))
})

const total = computed(() => groups.value.reduce((sum, g) => sum + g.docs.length, 0))

/**
 * Group titles are headings from the index page, so they carry the layer number
 * ("1. Get it running"). Rendered as a fragment id they keep spaces and a dot,
 * which no `#anchor` can address — so the id is a slug and the heading stays
 * intact for the reader.
 */
function groupId(group: string): string {
  return (
    group
      .toLowerCase()
      .replace(/^\d+\.\s*/, '')
      .replace(/[^\p{L}\p{N}]+/gu, '-')
      .replace(/^-|-$/g, '') || 'docs'
  )
}
</script>

<template>
  <div class="shell py-12 sm:py-16">
    <header class="max-w-xl">
      <h1
        class="text-balance font-semibold leading-tight tracking-[-0.025em]"
        style="font-size: clamp(1.75rem, 3.4vw, 2.4rem)"
      >
        {{ t('docs.title') }}
      </h1>
      <p class="mt-3 text-pretty text-sm leading-relaxed text-[var(--text-muted)]">
        {{ t('docs.lead') }}
      </p>
    </header>

    <div class="mt-7 flex max-w-lg items-center gap-2">
      <NInput
        v-model:value="term"
        :placeholder="t('docs.filter')"
        clearable
        size="large"
      />
      <NTag :bordered="false" class="shrink-0 font-mono">
        {{ total }}<span class="text-[var(--text-dim)]">/{{ docs.length }}</span>
      </NTag>
    </div>

    <NAlert v-if="error" type="error" :bordered="false" class="mt-6">{{ error }}</NAlert>

    <div v-if="loading" class="mt-10 space-y-8">
      <div v-for="index in 3" :key="index">
        <NSkeleton text style="width: 8rem" />
        <div class="mt-3 grid gap-3 sm:grid-cols-2 xl:grid-cols-3">
          <NSkeleton v-for="card in 3" :key="card" height="76px" :sharp="false" />
        </div>
      </div>
    </div>

    <div v-else data-reveal="doc-index" class="mt-10 space-y-10 reveal" :class="{ 'is-in': listIn }">
      <section v-for="bucket in groups" :id="groupId(bucket.group)" :key="bucket.group">
        <div class="mb-3 flex items-baseline gap-2 border-b border-[var(--line)] pb-2">
          <h2 class="text-sm font-semibold tracking-tight text-[var(--text)]">
            {{ groupLabel(bucket.group, locale) }}
          </h2>
          <span class="font-mono text-[0.7rem] text-[var(--text-dim)]">{{ bucket.docs.length }}</span>
        </div>

        <ul class="grid gap-2 sm:grid-cols-2 xl:grid-cols-3">
          <li v-for="doc in bucket.docs" :key="doc.slug">
            <LocalLink
              :to="`/docs/${doc.slug}`"
              class="group flex h-full flex-col gap-1 rounded-lg border border-transparent px-3 py-2.5 transition-colors hover:border-[var(--line)] hover:bg-[var(--card)]"
            >
              <span class="text-[0.9rem] font-medium text-[var(--text)] group-hover:text-[var(--color-accent)]">
                {{ doc.title }}
              </span>
              <span class="line-clamp-2 text-[0.78rem] leading-relaxed text-[var(--text-dim)]">
                {{ doc.summary }}
              </span>
            </LocalLink>
          </li>
        </ul>
      </section>

      <p v-if="total === 0" class="text-sm text-[var(--text-dim)]">{{ t('docs.empty') }}</p>
    </div>
  </div>
</template>
