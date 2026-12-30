<script setup lang="ts">
import { computed, nextTick, onMounted, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { useRoute } from 'vue-router'
import { useStorage } from '@vueuse/core'
import DocContent from '@/components/doc/DocContent.vue'
import DocSidebar from '@/components/doc/DocSidebar.vue'
import DocToc from '@/components/doc/DocToc.vue'
import DocPager from '@/components/doc/DocPager.vue'
import DocSearch from '@/components/doc/DocSearch.vue'
import { fetchDoc, fetchDocList } from '@/api/client'
import { useApiLang } from '@/composables/useDocSearch'
import type { DocMeta, DocPage } from '@/types/doc'

const { t } = useI18n()
const route = useRoute()
const dark = useStorage<boolean>('pir-site-dark', true)
const lang = useApiLang()

const docs = ref<DocMeta[]>([])
const page = ref<DocPage | null>(null)
const error = ref<string | null>(null)
const loading = ref(false)

const slug = computed(() => String(route.params.slug ?? ''))

async function loadDocs(): Promise<void> {
  try {
    docs.value = await fetchDocList(lang.value)
  } catch {
    // The page itself may still load; the sidebar just stays empty.
  }
}

async function loadPage(): Promise<void> {
  const target = slug.value
  if (!target) return
  loading.value = true
  error.value = null
  page.value = null
  try {
    page.value = await fetchDoc(target, lang.value)
    document.title = `${page.value.title} · pir`
    // The article just replaced its DOM: the scroll-spy needs the new headings.
    await nextTick()
  } catch {
    error.value = t('docs.notFound')
  } finally {
    loading.value = false
  }
}

onMounted(async () => {
  await Promise.all([loadDocs(), loadPage()])
})

watch(slug, loadPage)

/** The document body follows the UI language: the server keeps English in the
 * flat `docs/` tree and Chinese under `docs/zh/`, so a locale switch re-fetches
 * the page rather than showing an English body under Chinese chrome. */
watch(lang, async () => {
  await Promise.all([loadDocs(), loadPage()])
})
</script>

<template>
  <div class="shell py-10">
    <div class="grid gap-10 lg:grid-cols-[15.5rem_minmax(0,1fr)] xl:grid-cols-[15.5rem_minmax(0,1fr)_13rem]">
      <DocSidebar :docs="docs" :current="slug" class="lg:sticky lg:top-24 lg:self-start" />

      <div>
        <div class="mb-5 flex flex-col gap-3 lg:hidden">
          <LocalLink
            to="/docs"
            class="inline-flex min-h-9 items-center text-[0.8rem] text-[var(--text-dim)] hover:text-[var(--text)]"
          >
            ← {{ t('actions.backToDocs') }}
          </LocalLink>
          <DocSearch />
        </div>

        <DocContent :page="page" :dark="dark" :error="error" />

        <p
          v-if="page && !page.served_in_requested_lang"
          class="mt-6 rounded-lg border border-[var(--line)] px-3 py-2 text-[0.72rem] text-[var(--text-dim)]"
        >
          {{ t('docs.fallbackNotice', { lang: page.lang === 'zh' ? '中文' : 'English' }) }}
        </p>

        <DocPager v-if="page" :prev="page.prev" :next="page.next" />
      </div>

      <DocToc v-if="page" :entries="page.toc" />
    </div>
  </div>
</template>
