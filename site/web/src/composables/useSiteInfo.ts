import { readonly, ref } from 'vue'
import { fetchSiteInfo } from '@/api/client'
import { SITE_INFO_FALLBACK, type SiteInfo } from '@/types/doc'

/**
 * Repository facts, fetched once and shared by every component.
 *
 * The version, the wire protocol number and the catalog size are properties of
 * the repository, not of the page. Writing them into templates means every
 * release needs matching edits in several files, and a missed edit leaves the
 * site advertising a version that no longer exists — which is exactly the bug
 * this module removes. The server reads them from their real sources
 * (`CARGO_PKG_VERSION`, `pir_protocol::PROTOCOL_VERSION`, the catalog
 * directory) and hands them over in `/api/site`.
 *
 * The fallback exists for the case where the request fails: the page then shows
 * the numbers for the revision it was built from instead of rendering blanks.
 * That is a degradation, not a second source of truth.
 */
const info = ref<SiteInfo>(SITE_INFO_FALLBACK)
let started: Promise<void> | null = null

/** Fetch once; later callers share the same request. Never rejects. */
export function loadSiteInfo(): Promise<void> {
  started ??= fetchSiteInfo()
    .then((live) => {
      info.value = { ...SITE_INFO_FALLBACK, ...live }
    })
    .catch(() => {
      // Keep the fallback. A version banner is not worth an error dialog.
    })
  return started
}

export function useSiteInfo() {
  void loadSiteInfo()
  return readonly(info)
}

/** The fields `fillSiteFacts` reads — narrow enough to accept a readonly view. */
export type SiteFacts = {
  version: string
  protocol_version: number
  catalog: { providers: number; models: number }
  oauth_providers: number
}

/**
 * Fill `{providers}` / `{models}` / `{oauth}` / `{version}` / `{protocol}` in a
 * string.
 *
 * Data modules keep their copy as plain strings so the bilingual catalogs stay
 * declarative; the repository-dependent numbers are substituted here, at render
 * time, from the one live source.
 */
export function fillSiteFacts(text: string, info: SiteFacts): string {
  return text
    .replaceAll('{providers}', String(info.catalog.providers))
    .replaceAll('{models}', info.catalog.models.toLocaleString('en-US'))
    .replaceAll('{oauth}', String(info.oauth_providers))
    .replaceAll('{version}', info.version)
    .replaceAll('{protocol}', String(info.protocol_version))
}
