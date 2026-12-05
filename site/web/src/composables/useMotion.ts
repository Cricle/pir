import { ref } from 'vue'

/**
 * Whether this renderer can be trusted to run a CSS transition to completion.
 *
 * The check is not paranoia: a renderer with no compositor timeline (some
 * embedded webviews, some headless harnesses, anything that paints a single
 * static frame) accepts a `transition` and never moves it. That is harmless for
 * a hover colour, but two features here depend on transitions *finishing*:
 *
 *   - `<Transition>` in App.vue advances its leave inside `nextFrame()`, which
 *     is `requestAnimationFrame`. If frames never arrive the leave class sticks,
 *     `mode="out-in"` never mounts the incoming page, and clicking a link looks
 *     like it did nothing.
 *   - `.reveal` sections start at `opacity: 0` and need the transition to land
 *     them at 1.
 *
 * `motionEnabled` therefore starts false — no animation is the safe default —
 * and only becomes true when a probe transition is observed mid-flight. The
 * probe is sampled by a timer rather than a frame, because frames are the thing
 * that cannot be relied on: a 1s fade sampled at 60ms should read about 0.94,
 * while a transition that jumped reads 0 and a frozen one reads 1. A long
 * transition keeps that window wide, so a timer that fires late under load
 * still lands inside it.
 */
export const motionEnabled = ref(false)

const REDUCED = '(prefers-reduced-motion: reduce)'
let verdict: Promise<boolean> | null = null

const settle = (enabled: boolean): boolean => {
  motionEnabled.value = enabled
  document.documentElement.dataset.motion = enabled ? 'on' : 'off'
  return enabled
}

const probe = (): Promise<boolean> =>
  new Promise((resolve) => {
    if (window.matchMedia(REDUCED).matches) {
      resolve(settle(false))
      return
    }
    // A hidden tab legitimately freezes transitions, so there is nothing to
    // learn — and nothing to animate yet. Assume a live clock; if it is wrong
    // the worst case is a page that animates when it is finally looked at.
    if (document.hidden) {
      resolve(settle(true))
      return
    }

    const element = document.createElement('div')
    element.setAttribute('aria-hidden', 'true')
    element.style.cssText =
      'position:fixed;left:-4px;top:-4px;width:1px;height:1px;opacity:1;' +
      'pointer-events:none;transition:opacity 1000ms linear'
    document.body.appendChild(element)
    // Commit the starting style, or there is nothing to interpolate from.
    void element.offsetHeight
    element.style.opacity = '0'

    window.setTimeout(() => {
      const value = Number.parseFloat(getComputedStyle(element).opacity)
      element.remove()
      // Expected ~0.94 at 60ms. The window is deliberately wide (a transition
      // that is merely slow must not be mistaken for a dead one), but narrow
      // enough to exclude "never moved" (1) and "skipped to the end" (0).
      resolve(settle(Number.isFinite(value) && value > 0.4 && value < 0.999))
    }, 60)
  })

/**
 * Settle `motionEnabled` once, and resolve with the verdict.
 *
 * `main.ts` awaits this before mounting the app, so every component — and the
 * `v-if` that picks between an animated and a plain route transition — sees a
 * final value on its first render. Deciding after mount would swap the wrapper
 * component and remount the route, which means a second fetch and a visible
 * flash. The cost is one 60ms timer, well under the bundle-load time the page
 * already spends.
 */
export function initMotion(): Promise<boolean> {
  verdict ??= probe()
  return verdict
}
