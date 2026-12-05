<script setup lang="ts">
import { computed, onMounted, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { useRouter } from 'vue-router'
import { NInput, NIcon, NSpin } from 'naive-ui'
import { SearchOutline } from '@vicons/ionicons5'
import { useDocSearch, type SearchHit } from '@/composables/useDocSearch'

const { t } = useI18n()
const router = useRouter()
const { ensureLoaded, query, loaded } = useDocSearch()

const term = ref('')
const loading = ref(false)
const hits = ref<SearchHit[]>([])
const open = ref(false)

onMounted(async () => {
  loading.value = true
  try {
    await ensureLoaded()
  } finally {
    loading.value = false
  }
})

function onInput(value: string): void {
  term.value = value
  hits.value = value.trim() ? query(value) : []
  open.value = true
}

function go(slug: string): void {
  open.value = false
  term.value = ''
  hits.value = []
  void router.push(`/docs/${slug}`)
}

/** Delay the close so a click on a result still lands (blur fires first). */
function closeLater(): void {
  window.setTimeout(() => {
    open.value = false
  }, 160)
}

const hasHits = computed(() => hits.value.length > 0)
</script>

<template>
  <div class="relative w-full">
    <NInput
      :value="term"
      :placeholder="t('actions.searchPlaceholder')"
      clearable
      size="large"
      @update:value="onInput"
      @focus="open = true"
      @blur="closeLater"
    >
      <template #prefix>
        <NIcon :component="SearchOutline" />
      </template>
      <template #suffix>
        <NSpin v-if="loading" :size="14" />
      </template>
    </NInput>

    <div
      v-if="open && term.trim() && loaded"
      class="absolute inset-x-0 top-full z-40 mt-2 overflow-hidden rounded-xl border border-[var(--line)] bg-[var(--card)] shadow-xl"
    >
      <ul v-if="hasHits" class="max-h-80 overflow-y-auto py-1">
        <li v-for="hit in hits" :key="hit.slug">
          <button
            type="button"
            class="w-full px-3.5 py-2.5 text-left transition-colors hover:bg-[var(--card-hover)]"
            @mousedown.prevent="go(hit.slug)"
          >
            <span class="flex items-baseline gap-2">
              <span class="text-sm font-medium text-[var(--text)]">{{ hit.title }}</span>
              <span class="font-mono text-[0.65rem] uppercase tracking-wider text-[var(--text-dim)]">
                {{ hit.group }}
              </span>
            </span>
            <span class="mt-0.5 block truncate text-[0.75rem] text-[var(--text-dim)]">
              {{ hit.snippet }}
            </span>
          </button>
        </li>
      </ul>
      <p v-else class="px-3.5 py-4 text-sm text-[var(--text-dim)]">{{ t('actions.noResults') }}</p>
    </div>
  </div>
</template>
