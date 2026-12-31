import type { DocMeta, DocPage, SearchEntry, SiteInfo } from '@/types/doc'

/**
 * The site's only network boundary. Every call hits the `pir-site` server,
 * which serves this API itself — there are no third-party endpoints anywhere in
 * the app.
 *
 * Every docs endpoint takes `?lang=`: the server keeps English in the flat
 * `docs/` tree and Chinese under `docs/zh/`, and falls back to the other
 * language when a page has not been translated yet. The response's
 * `lang`/`served_in_requested_lang` fields say which one actually answered.
 */
export type ApiLang = 'en' | 'zh'

async function getJson<T>(path: string, lang?: ApiLang, signal?: AbortSignal): Promise<T> {
  const url = lang ? `${path}${path.includes('?') ? '&' : '?'}lang=${lang}` : path
  const response = await fetch(url, {
    signal,
    headers: { accept: 'application/json' },
  })
  if (!response.ok) {
    throw new Error(`${url} → ${response.status} ${response.statusText}`)
  }
  return (await response.json()) as T
}

export function fetchSiteInfo(signal?: AbortSignal): Promise<SiteInfo> {
  return getJson<SiteInfo>('/api/site', undefined, signal)
}

export function fetchDocList(lang: ApiLang, signal?: AbortSignal): Promise<DocMeta[]> {
  return getJson<DocMeta[]>('/api/docs', lang, signal)
}

export function fetchDoc(slug: string, lang: ApiLang, signal?: AbortSignal): Promise<DocPage> {
  return getJson<DocPage>(`/api/docs/${encodeURIComponent(slug)}`, lang, signal)
}

export function fetchSearchIndex(lang: ApiLang, signal?: AbortSignal): Promise<SearchEntry[]> {
  return getJson<SearchEntry[]>('/api/docs/index', lang, signal)
}
