import { onBeforeUnmount, onMounted, ref } from 'vue'
import { motionEnabled } from '@/composables/useMotion'

/**
 * Scroll-reveal without template refs.
 *
 * Content starts at a small offset with zero opacity; the first time it enters
 * the viewport it fades/rises into place. One-way — once revealed, never hidden
 * again, because a page that animates every time you scroll up feels broken
 * rather than lively.
 *
 * Why `data-reveal` instead of a template ref: the pages here mount inside a
 * keyed wrapper that is replaced on every navigation, and a ref bound in that
 * tree can still be null at `onMounted`. Looking the element up by a data
 * attribute in the same tick is boring and always works.
 *
 * Why not `IntersectionObserver`: it is the obvious tool, but it is unreliable
 * in embedded webviews and some headless/automation harnesses, where callbacks
 * are simply never delivered — and the failure mode is invisible content.
 *
 * Why the polling fallback: scroll and resize listeners make the reaction
 * instant, but neither is guaranteed to be delivered (embedded webviews,
 * programmatic scrolls in automation). So a 200ms timer also re-checks the
 * sections that have not appeared yet. It costs one `getBoundingClientRect()`
 * per pending section, only while something is pending, and stops as soon as
 * the last one settles — in the steady state it costs nothing.
 *
 * When the renderer cannot run transitions at all, `motionEnabled` is false and
 * every section settles immediately; the stylesheet has already forced them to
 * their visible end state. Content first, motion second.
 */

type Pending = { element: Element; settle: () => void }

const pending = new Set<Pending>()
let pollTimer = 0

const inView = (element: Element): boolean => {
  const rect = element.getBoundingClientRect()
  const fold = window.innerHeight || 0
  // Trigger a little before the element is fully on screen, so the motion has
  // finished by the time the reader is actually looking at it.
  return rect.top < fold * 0.94 && rect.bottom > 0
}

const flush = (): void => {
  for (const entry of pending) {
    if (!inView(entry.element)) continue
    pending.delete(entry)
    entry.settle()
  }
  if (pending.size === 0) stopListening()
}

const poll = (): void => {
  pollTimer = 0
  flush()
  if (pending.size === 0) return
  pollTimer = window.setTimeout(poll, 200)
}

const schedule = (): void => {
  if (pollTimer !== 0) return
  pollTimer = window.setTimeout(poll, 16)
}

const stopListening = (): void => {
  window.removeEventListener('scroll', schedule)
  window.removeEventListener('resize', schedule)
  if (pollTimer !== 0) {
    window.clearTimeout(pollTimer)
    pollTimer = 0
  }
}

const startListening = (): void => {
  window.addEventListener('scroll', schedule, { passive: true })
  window.addEventListener('resize', schedule, { passive: true })
  if (pollTimer !== 0) return
  pollTimer = window.setTimeout(poll, 32)
}

export function useReveal(key: string) {
  const revealed = ref(false)
  let entry: Pending | null = null
  let settled = false

  const settle = (): void => {
    if (settled) return
    settled = true
    revealed.value = true
    if (entry) pending.delete(entry)
    entry = null
    if (pending.size === 0) stopListening()
  }

  onMounted(() => {
    const element = document.querySelector(`[data-reveal="${key}"]`)
    // No animation clock, or nothing to animate: show it at once. The motion
    // verdict is already settled before the app mounts (see main.ts), so this
    // read is final.
    if (!motionEnabled.value || !element) {
      settle()
      return
    }

    entry = { element, settle }
    pending.add(entry)
    startListening()
  })

  onBeforeUnmount(() => {
    if (entry) pending.delete(entry)
    entry = null
    if (pending.size === 0) stopListening()
  })

  return { revealed }
}

/**
 * A stagger delay for item `index` of a list, capped so a 40-item grid does
 * not take four seconds to finish appearing.
 */
export function stagger(index: number, step = 55, max = 440): number {
  return Math.min(index * step, max)
}
