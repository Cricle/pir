import { onBeforeUnmount, ref, watch } from 'vue'
import { usePreferredReducedMotion } from '@vueuse/core'
import type { DocPage } from '@/types/doc'
import { motionEnabled } from '@/composables/useMotion'

/**
 * Scroll-spy for the docs table of contents.
 *
 * Deliberately *not* an `IntersectionObserver`: that is the usual tool, but its
 * callbacks are simply not delivered in some embedded webviews and automation
 * harnesses, which leaves the TOC permanently unhighlighted. A throttled scroll
 * listener reads `getBoundingClientRect()` on the heading elements of a single
 * article — a handful of reads per 100ms while scrolling — and cannot silently
 * stop working.
 *
 * The active entry is the last heading whose top has passed the reading line
 * (the same 88px the sticky header occupies), so the highlight follows what is
 * actually at the top of the viewport rather than what happens to intersect.
 * At the bottom of the page the last entry wins, because the final heading can
 * never reach the line once the document stops scrolling.
 */
export function useScrollSpy(sections: () => DocPage['toc']) {
  const active = ref<string>('')
  const targets = ref<HTMLElement[]>([])

  const READING_LINE = 88
  let tick = 0
  let layout = 0
  let lastRun = 0

  function measure(): void {
    const elements = targets.value
    if (elements.length === 0) return
    let current = elements[0]?.id ?? ''
    for (const element of elements) {
      if (element.getBoundingClientRect().top - READING_LINE > 0) break
      current = element.id
    }
    const scrolledToBottom =
      window.innerHeight + window.scrollY >= document.documentElement.scrollHeight - 2
    if (scrolledToBottom) current = elements[elements.length - 1]?.id ?? current
    if (current) active.value = current
  }

  function schedule(): void {
    if (tick !== 0) return
    tick = window.setTimeout(() => {
      tick = 0
      const now = Date.now()
      // Coalesce bursts: a 100ms floor is imperceptible in a TOC and keeps a
      // long article's scroll handler off the hot path.
      if (now - lastRun < 100) return
      lastRun = now
      measure()
    }, 16)
  }

  /** Layout of a just-replaced article settles on the next macrotask. */
  function queueMeasure(): void {
    if (layout !== 0) window.clearTimeout(layout)
    layout = window.setTimeout(() => {
      layout = 0
      measure()
    }, 32)
  }

  watch(
    sections,
    (list) => {
      targets.value = list
        .map((entry) => document.getElementById(entry.id))
        .filter((element): element is HTMLElement => element !== null)
      // The article was just replaced; the browser has not laid it out yet.
      queueMeasure()
    },
    { immediate: true, flush: 'post' },
  )
  // A page that never scrolls (a short article, or a reload at the top) still
  // needs its first highlight, and the article may be laid out after the
  // watch above ran.
  queueMeasure()

  window.addEventListener('scroll', schedule, { passive: true })
  window.addEventListener('resize', schedule, { passive: true })
  onBeforeUnmount(() => {
    window.removeEventListener('scroll', schedule)
    window.removeEventListener('resize', schedule)
    if (tick !== 0) window.clearTimeout(tick)
    if (layout !== 0) window.clearTimeout(layout)
  })

  return { active, targets }
}

export function useSmoothScroll() {
  const reduced = usePreferredReducedMotion()
  return (id: string): void => {
    const element = document.getElementById(id)
    if (!element) return
    element.scrollIntoView({
      // An explicit `smooth` overrides the stylesheet, so the motion verdict
      // has to be honoured here too: on a renderer with no animation clock a
      // smooth scroll never arrives and the anchor appears dead.
      behavior: reduced.value === 'reduce' || !motionEnabled.value ? 'auto' : 'smooth',
      block: 'start',
    })
  }
}

/** Group a flat list into ordered buckets, preserving first-seen group order. */
export function groupBy<T extends { group: string }>(items: T[]): { group: string; items: T[] }[] {
  const order: string[] = []
  const buckets = new Map<string, T[]>()
  for (const item of items) {
    if (!buckets.has(item.group)) {
      buckets.set(item.group, [])
      order.push(item.group)
    }
    buckets.get(item.group)?.push(item)
  }
  return order.map((group) => ({ group, items: buckets.get(group) ?? [] }))
}
