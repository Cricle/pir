import { createApp } from 'vue'
import App from './App.vue'
import LocalLink from './components/ui/LocalLink.vue'
import { router } from './router'
import { i18n } from './i18n'
import { initMotion } from './composables/useMotion'
import './styles/tailwind.css'
import './styles/markdown.css'

/**
 * `initMotion` runs a 60ms probe that decides whether this renderer can run a
 * transition to completion, and sets `data-motion` on <html>. Mounting is
 * deferred until it reports, so the very first render already knows: with
 * motion, sections start hidden and reveal on scroll and routes cross-fade;
 * without it, everything is visible immediately and routes swap instantly.
 *
 * Without the wait the decision would land after mount and flip the route
 * wrapper, remounting the current page — a flash and a duplicate fetch on
 * exactly the renderers that cope worst with it.
 */
void initMotion().then(() => {
  // `LocalLink` is the locale-aware `RouterLink`; registering it once means a
  // page never has to remember the `/zh` prefix by hand.
  createApp(App).component('LocalLink', LocalLink).use(router).use(i18n).mount('#app')
})
