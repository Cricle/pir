import { computed, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import MiniSearch from 'minisearch'
import { fetchSearchIndex, type ApiLang } from '@/api/client'
import type { SearchEntry } from '@/types/doc'

/**
 * Client-side full-text search over the docs the server exposes.
 *
 * MiniSearch is built once per language from `/api/docs/index?lang=…` and then
 * queried locally, so typing never hits the network. The index is fetched
 * lazily: the landing page does not pay for it. Both language indexes are kept
 * after the first build so switching EN ⇄ 中文 is instant.
 */
export interface SearchHit {
  slug: string
  title: string
  group: string
  snippet: string
}

interface Index {
  entries: SearchEntry[]
  search: MiniSearch<SearchEntry>
}

const indexes = new Map<ApiLang, Index>()
const pending = new Map<ApiLang, Promise<Index>>()
const loaded = ref(false)

function build(entries: SearchEntry[]): Index {
  const search = new MiniSearch<SearchEntry>({
    fields: ['title', 'text', 'group'],
    storeFields: ['slug', 'title', 'group', 'text'],
    searchOptions: {
      boost: { title: 3, group: 1.5 },
      fuzzy: 0.2,
      prefix: true,
    },
  })
  search.addAll(entries)
  return { entries, search }
}

function load(lang: ApiLang): Promise<Index> {
  const cached = indexes.get(lang)
  if (cached) return Promise.resolve(cached)

  let awaiting = pending.get(lang)
  if (!awaiting) {
    awaiting = fetchSearchIndex(lang).then((entries) => {
      const index = build(entries)
      indexes.set(lang, index)
      pending.delete(lang)
      loaded.value = true
      return index
    })
    // A failed fetch must not poison the cache, otherwise a transient server
    // hiccup would disable search until reload.
    awaiting.catch(() => pending.delete(lang))
    pending.set(lang, awaiting)
  }
  return awaiting
}

export function useDocSearch() {
  const { locale } = useI18n()
  const lang = computed<ApiLang>(() => (locale.value === 'zh' ? 'zh' : 'en'))

  async function ensureLoaded(): Promise<void> {
    await load(lang.value)
  }

  function query(term: string, limit = 8): SearchHit[] {
    const trimmed = term.trim()
    const index = indexes.get(lang.value)
    if (!index || !trimmed) return []
    return index.search.search(trimmed).slice(0, limit).map((result) => {
      const stored = result as unknown as SearchEntry
      return {
        slug: stored.slug,
        title: stored.title,
        group: stored.group,
        snippet: snippetFor(stored.text, trimmed),
      }
    })
  }

  return { loaded, ensureLoaded, query, lang }
}

/** The current docs language as the API expects it. */
export function useApiLang() {
  const { locale } = useI18n()
  return computed<ApiLang>(() => (locale.value === 'zh' ? 'zh' : 'en'))
}

/** The first window around the match, so the result list shows context. */
function snippetFor(text: string, term: string): string {
  const flat = text.replace(/\s+/g, ' ').trim()
  const at = flat.toLowerCase().indexOf(term.toLowerCase())
  if (at < 0) return flat.slice(0, 140)
  const start = Math.max(0, at - 50)
  return `${start > 0 ? '…' : ''}${flat.slice(start, start + 160)}…`
}

/**
 * Filter the plain doc list by title/summary — used by the docs index page,
 * where a full search index would be overkill.
 */
export function useDocFilter<T extends { title: string; summary: string; group: string }>(
  items: () => T[],
) {
  const term = ref('')
  const filtered = computed(() => {
    const needle = term.value.trim().toLowerCase()
    if (!needle) return items()
    return items().filter(
      (item) =>
        item.title.toLowerCase().includes(needle) ||
        item.summary.toLowerCase().includes(needle) ||
        item.group.toLowerCase().includes(needle),
    )
  })
  return { term, filtered }
}
