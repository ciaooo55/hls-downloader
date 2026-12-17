import { describe, expect, it } from 'vitest'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { CONTENT_STYLE } from './contentStyle'
import { THEME_BASE_CSS } from './theme'

/*
 * Button motion guards
 * --------------------
 * The overlay and popup used to ship buttons that either had no transition at
 * all (`.video-more`, `.hover-action`, `.scan-button`, `.empty-retry`,
 * `.copy-link`, `.update-notice button`) or declared a
 * `transform` transition that no state ever changed — `.video-download` listed
 * `transform .16s` while `:hover` only touched the background and `:active`
 * only swapped the cursor. Every click therefore read as a hard colour cut.
 *
 * These tests pin the fix: every interactive button must declare a transition,
 * must visibly respond on press, and both motion surfaces must honour
 * `prefers-reduced-motion` by disabling transitions *and* animations.
 */

const extensionRoot = fileURLToPath(new URL('../', import.meta.url))
const content = readFileSync(`${extensionRoot}/lib/contentStyle.ts`, 'utf8')
const popupCss = readFileSync(`${extensionRoot}/entrypoints/popup/style.css`, 'utf8')

/** Extract the shadow-DOM stylesheet the content script installs. */
function overlayCss(): string {
  const start = content.indexOf('.video-buttons{position:fixed')
  expect(start, 'overlay stylesheet marker').toBeGreaterThan(-1)
  return content.slice(start, content.indexOf('`', start))
}

/**
 * selector -> joined declarations. Rules are split first and the selector list
 * second, so an entry sitting in the middle of a comma-separated list (the
 * shared motion rule is one such list) is found just like a standalone one.
 * Repeated selectors accumulate, matching how the cascade merges them.
 */
function rules(css: string): Map<string, string> {
  const out = new Map<string, string>()
  // Strip comments first: a comment directly above a rule would otherwise be
  // glued onto that rule's selector text and break the lookup.
  const sheet = css.replace(/\/\*[\s\S]*?\*\//g, ' ')
  for (const match of sheet.matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
    for (const selector of match[1].split(',')) {
      const key = selector.trim()
      if (!key) continue
      out.set(key, `${out.get(key) ?? ''} ${match[2]}`)
    }
  }
  return out
}

/**
 * True when any rule for `selector` matches `property`. Extra pseudo classes
 * count, so `.scan-button:active` also matches the real selector
 * `.scan-button:active:not(:disabled)`.
 */
function declares(css: string, selector: string, property: RegExp): boolean {
  for (const [key, body] of rules(css)) {
    const isRule = key === selector || [':', '.', ' '].some(sep => key.startsWith(`${selector}${sep}`))
    if (isRule && property.test(body)) return true
  }
  return false
}

describe('overlay button motion', () => {
  const css = overlayCss()
  // One shared rule drives the transition for every overlay control; the
  // per-state rules below then say what actually moves.
  const sharedTransition = '.video-download,.video-more,.hover-action,.pin,.close,.download{transition:'

  it('gives every overlay control a transition', () => {
    // `.video-more` and `.hover-action` had none at all, and `.video-download`
    // transitioned `transform` while no state ever changed it.
    expect(css).toContain(sharedTransition)
  })

  it('moves the download button on hover and on press', () => {
    expect(declares(css, '.video-download:hover', /transform:\s*translateY\(-1px\)/)).toBe(true)
    expect(declares(css, '.video-download:active', /transform:\s*scale\(/)).toBe(true)
  })

  it('moves the more button and the hover actions on press', () => {
    expect(declares(css, '.video-more:active', /transform:\s*scale\(/)).toBe(true)
    expect(declares(css, '.hover-action:active', /transform:\s*scale\(/)).toBe(true)
  })

  it('moves the panel buttons on press', () => {
    expect(declares(css, '.pin:active', /transform:\s*scale\(/)).toBe(true)
    expect(declares(css, '.close:active', /transform:\s*scale\(/)).toBe(true)
    expect(declares(css, '.download:active', /transform:\s*scale\(/)).toBe(true)
  })

  it('suppresses button motion while the control is being dragged', () => {
    // Dragging rewrites the group's left/top; a button transform on top of
    // that reads as the control jittering instead of following the pointer.
    expect(declares(css, '.video-action-group.dragging .video-download', /transform:\s*none/)).toBe(true)
    expect(declares(css, '.video-action-group.dragging .video-more', /transform:\s*none/)).toBe(true)
  })

  it('keeps the identifying state free of interaction feedback', () => {
    // "identifying" is aria-disabled; lifting it on hover would imply it is
    // clickable before the resource has been resolved.
    expect(declares(css, '.video-download.identifying:hover', /transform:\s*none/)).toBe(true)
  })
})

describe('popup button motion', () => {
  // Buttons styled from scratch in the popup sheet rather than inheriting
  // `.hlsd-button`, which already had a full hover/active pair.
  const bespoke = [
    '.update-notice button',
    '.scan-button',
    '.empty-retry',
    '.copy-link',
    '.restore-site-prompts',
    '.view-tab',
  ]

  for (const selector of bespoke) {
    it(`${selector} declares a transition`, () => {
      expect(declares(popupCss, selector, /transition:/), selector).toBe(true)
    })
  }

  it('gives every pressable bespoke button colour or scale feedback on press', () => {
    // 固定排版的文字按钮可以改变底色，无需所有控件都缩放。
    for (const selector of bespoke) {
      const active = /\s/.test(selector) ? `${selector}:active` : selector.replace(/^([.\w-]+)/, '$1:active')
      expect(declares(popupCss, active, /transform:\s*scale\(|background(?:-color)?:/), `${selector} has no press feedback`).toBe(true)
    }
  })

  it('keeps the shared .hlsd-button press feedback intact', () => {
    const theme = readFileSync(`${extensionRoot}/lib/theme.ts`, 'utf8')
    expect(theme).toContain('.hlsd-button:active:not(:disabled){transform:scale(.975)}')
  })
})

describe('reduced motion', () => {
  it('stops button motion, the sending spinner and disclosure transitions', () => {
    for (const css of [CONTENT_STYLE, popupCss + THEME_BASE_CSS]) {
      const reduced = css.split(/@media\s*\(prefers-reduced-motion:\s*reduce\)/)[1]
      for (const selector of ['*', '*::before', '*::after']) {
        expect(declares(reduced, selector, /transition:\s*none\s*!important/)).toBe(true)
        expect(declares(reduced, selector, /animation:\s*none\s*!important/)).toBe(true)
      }
      expect(declares(reduced, 'button', /transform:\s*none\s*!important/)).toBe(true)
    }
  })
})

describe('pressed and in-flight states (slice 1 · round 2)', () => {
  const themeCss = readFileSync(`${extensionRoot}/lib/theme.ts`, 'utf8')
  it('primary buttons darken on press instead of only shrinking', () => {
    expect(themeCss).toContain('.hlsd-button.primary:active:not(:disabled){background:var(--primary-pressed)}')
    expect(themeCss.match(/--primary-pressed:#[0-9a-f]{6}/g)?.length).toBe(2)
  })
  it('overlay in-flight states stay fully opaque and show progress', () => {
    const css = overlayCss()
    for (const state of ['sending', 'confirming', 'queued', 'done']) {
      expect(css).toContain(`button[data-state=${state}][disabled]`)
    }
    expect(css).toMatch(/button\[data-state=sending\]::before\{[^}]*animation:hlsd-overlay-spin/)
    expect(css).toContain('@keyframes hlsd-overlay-spin')
  })
})

describe("focus ring token", () => {
  it("matches the desktop focus-ring colors in both themes and is used for keyboard focus", async () => {
    const theme = await import("./theme");
    const css = Object.values(theme).filter((v) => typeof v === "string").join("\n");
    expect(css).toContain("--focus-ring:#5bd5f5");
    expect(css).toContain("--focus-ring:#0062cc");
    expect(css).toContain(".hlsd-button:focus-visible{outline:2px solid var(--focus-ring)");
  });
});
