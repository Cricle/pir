export interface DocMeta {
  slug: string
  title: string
  summary: string
  group: string
  /** Language the returned title/summary are actually in. */
  lang?: string
}

export interface TocEntry {
  level: number
  id: string
  text: string
}

export interface DocNeighbour {
  slug: string
  title: string
}

export interface DocPage {
  slug: string
  title: string
  html: string
  toc: TocEntry[]
  updated_at: number | null
  /** Language the returned body is actually in. */
  lang: string
  /**
   * True when the page exists in the requested language. False when the
   * requested language had no page and a fallback answered — `lang` says which
   * language answered instead.
   */
  served_in_requested_lang: boolean
  prev: DocNeighbour | null
  next: DocNeighbour | null
}

export interface SearchEntry {
  slug: string
  title: string
  group: string
  text: string
  lang?: string
}

/**
 * Group titles come from the per-language index page, so the Chinese tree
 * already carries Chinese headings and needs no mapping. This stays as the
 * seam for a *mixed* tree — a legacy English index served to a zh reader — and
 * is keyed on the headings the flat index used before the handbook was layered
 * by reader task.
 */
export const GROUP_LABELS_ZH: Record<string, string> = {
  'Start here': '从这里开始',
  'Running the agent': '运行智能体',
  'Models and providers': '模型与 Provider',
  'Extending pir': '扩展 pir',
  Builtins: '内置能力',
  'Remote and integrations': '远程与集成',
  Internals: '内部实现',
  'Project history': '项目历史',
  Docs: '文档',
}

export function groupLabel(group: string, locale: string): string {
  return locale === 'zh' ? (GROUP_LABELS_ZH[group] ?? group) : group
}

export interface SiteInfo {
  name: string
  description: string
  version: string
  license: string
  protocol_version: number
  repository: string
  docs_url: string
  crates_url: string
  langs?: string[]
  /** Provider and model counts, counted from the embedded catalog at startup. */
  catalog: { providers: number; models: number }
  /** Providers with a built-in OAuth flow. */
  oauth_providers: number
}

/**
 * What the frontend shows before (or instead of) `/api/site` answers.
 *
 * The numbers are the ones the server would report for this revision, so a
 * failed request degrades to "slightly stale" rather than to a blank banner.
 * Everything else in the UI reads the live value, so there is exactly one place
 * to update if this ever needs to: here.
 */
export const SITE_INFO_FALLBACK: SiteInfo = {
  name: 'pir',
  description: 'Pi coding agent, reimagined in Rust',
  version: '0.3.5-rc.4',
  license: 'MIT OR Apache-2.0',
  protocol_version: 8,
  repository: 'https://github.com/Cricle/pir',
  docs_url: 'https://docs.rs/pir-sdk',
  crates_url: 'https://crates.io/crates/pir-sdk',
  langs: ['en', 'zh'],
  catalog: { providers: 43, models: 1782 },
  oauth_providers: 9,
}

/** Lower-case and strip punctuation so `/api/docs/FooBar` still resolves. */
export function normalizeSlug(input: string): string {
  return input
    .trim()
    .replace(/^\/+|\/+$/g, '')
    .replace(/\.md$/i, '')
    .toLowerCase()
}
