<script setup lang="ts">
import { computed } from 'vue'
import { useWindowScroll, useWindowSize } from '@vueuse/core'

/**
 * The reading-progress hairline at the top of the page.
 *
 * Two pixels of accent colour, scaled with a transform so the browser never
 * lays out on scroll — `scaleX` stays on the compositor. It is hidden when the
 * document is shorter than the viewport, and `aria-hidden` because it carries
 * information the scrollbar already conveys.
 */
const { y } = useWindowScroll()
const { height } = useWindowSize()

const progress = computed(() => {
  const scrollable = document.documentElement.scrollHeight - height.value
  if (scrollable <= 0) return 0
  return Math.min(1, Math.max(0, y.value / scrollable))
})

const visible = computed(() => progress.value > 0.002 && progress.value < 0.998)
</script>

<template>
  <div
    class="pointer-events-none fixed inset-x-0 top-0 z-[60] h-[2px] origin-left bg-[var(--color-accent)]"
    :style="{ transform: `scaleX(${progress})`, opacity: visible ? 1 : 0 }"
    style="transition: opacity 200ms linear"
    aria-hidden="true"
  />
</template>
