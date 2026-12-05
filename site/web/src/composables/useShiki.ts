import { createHighlighterCore, type HighlighterCore } from 'shiki/core'
import { createOnigurumaEngine } from 'shiki/engine/oniguruma'

/**
 * One shared highlighter for the whole app, built from *explicit* grammars.
 *
 * Importing from `shiki` (rather than `shiki/core` + individual grammars) pulls
 * every bundled language into the output — including cpp and emacs-lisp, at
 * ~600-780 kB each. The site only ever shows six languages, so they are the
 * only ones that get compiled in.
 */
const LANGS = ['bash', 'rust', 'toml', 'json', 'javascript', 'typescript', 'markdown']

let pending: Promise<HighlighterCore> | null = null

async function load(): Promise<HighlighterCore> {
  pending ??= createHighlighterCore({
    themes: [
      import('@shikijs/themes/vitesse-dark'),
      import('@shikijs/themes/vitesse-light'),
    ],
    langs: [
      import('@shikijs/langs/bash'),
      import('@shikijs/langs/rust'),
      import('@shikijs/langs/toml'),
      import('@shikijs/langs/json'),
      import('@shikijs/langs/javascript'),
      import('@shikijs/langs/typescript'),
      import('@shikijs/langs/markdown'),
    ],
    engine: createOnigurumaEngine(import('shiki/wasm')),
  })
  return pending
}

export async function highlight(code: string, language: string, dark: boolean): Promise<string> {
  const highlighter = await load()
  const theme = dark ? 'vitesse-dark' : 'vitesse-light'
  const lang = LANGS.includes(language) ? language : 'markdown'
  return highlighter.codeToHtml(code.trimEnd(), { lang, theme })
}

/**
 * Highlight every `<pre><code class="language-x">` block inside a rendered
 * markdown container in place. Falls back silently: if shiki fails, the plain
 * `<pre>` from the server stays exactly as it was.
 */
export async function highlightWithin(root: HTMLElement, dark: boolean): Promise<void> {
  const blocks = Array.from(root.querySelectorAll<HTMLElement>('pre > code'))
  await Promise.all(
    blocks.map(async (block) => {
      const pre = block.parentElement
      if (!pre || pre.dataset.highlighted === 'true') return
      const match = /language-([\w-]+)/.exec(block.className)
      const language = match?.[1] ?? 'markdown'
      try {
        const html = await highlight(block.textContent ?? '', language, dark)
        const wrapper = document.createElement('div')
        wrapper.innerHTML = html
        const replacement = wrapper.firstElementChild
        if (replacement instanceof HTMLElement) {
          pre.replaceWith(replacement)
          replacement.dataset.highlighted = 'true'
        }
      } catch {
        // Leave the server's plain block alone.
      }
    }),
  )
}
