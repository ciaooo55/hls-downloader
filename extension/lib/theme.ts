/**
 * Shared design tokens for every extension surface (popup and in-page
 * shadow-DOM panels), aligned with the desktop app's iOS grouped palette
 * so the browser surface and native workbench read as one product family.
 *
 * Theme resolution: the stored preference is 'auto' | 'dark' | 'light'.
 * 'auto' is resolved against prefers-color-scheme in JS and a concrete
 * `data-hlsd-theme` attribute is stamped on the surface root, so the same
 * token block works identically in documents and shadow roots.
 */

export type ThemePreference = 'auto' | 'dark' | 'light'
export type ResolvedTheme = 'dark' | 'light'

export const THEME_STORAGE_KEY = 'themePreference'
export const RESOLVED_THEME_STORAGE_KEY = 'hlsd_resolved_theme'

export const THEME_TOKENS_CSS = `
[data-hlsd-theme="dark"]{
  color-scheme:dark;
  --bg:#111113;--surface:#242426;--surface-2:#1c1c1e;--surface-3:#303034;--surface-hover:#343438;
  --border:#38383b;--control-border:#98989d;--text:#f5f5f7;--muted:#c4c4cc;--faint:#b3b3bd;
  --primary:#5bd5f5;--primary-hover:#82e2fa;--primary-pressed:#42bcd9;--focus-ring:#5bd5f5;--on-primary:#102127;
  --green:#3ccf7a;--amber:#f5a524;--red:#ff7a73;--purple:#b69cff;
  --primary-ink:#8be4fa;--green-ink:#62e19c;--amber-ink:#ffca6b;--red-ink:#ff9b95;--purple-ink:#d0c0ff;
  --shadow:rgba(0,0,0,.24);--shadow-sm:0 1px 2px rgba(0,0,0,.12);--shadow-md:0 4px 14px rgba(0,0,0,.24);--shadow-lg:0 12px 28px rgba(0,0,0,.4);--rail:#1c1c1e;
  --glass-bg:rgba(28,28,30,.92);--glass-strong:rgba(28,28,30,.97);--glass-border:rgba(255,255,255,.12);--glass-rim:rgba(255,255,255,.16);
  --overlay-border:#48484a;
  --radius:9px;--radius-lg:14px;--radius-pill:999px;
  --z-extension-overlay:2147483647;--z-extension-video:2147483646;
}
[data-hlsd-theme="light"]{
  color-scheme:light;
  --bg:#f2f2f7;--surface:#ffffff;--surface-2:#f2f2f7;--surface-3:#e5e5ea;--surface-hover:#eaeaf0;
  --border:#e5e5ea;--control-border:#7c7c80;--text:#1c1c1e;--muted:#54545c;--faint:#62626b;
  --primary:#0062cc;--primary-hover:#0057b8;--primary-pressed:#004a9f;--focus-ring:#0062cc;--on-primary:#ffffff;
  --green:#157f3c;--amber:#b54708;--red:#c4271b;--purple:#6941c6;
  --primary-ink:#004fa8;--green-ink:#0d5c28;--amber-ink:#92400e;--red-ink:#9a1d17;--purple-ink:#4b2f91;
  --shadow:rgba(0,0,0,.08);--shadow-sm:0 1px 2px rgba(0,0,0,.04);--shadow-md:0 4px 14px rgba(0,0,0,.08);--shadow-lg:0 12px 28px rgba(0,0,0,.16);--rail:#f2f2f7;
  --glass-bg:rgba(255,255,255,.86);--glass-strong:rgba(255,255,255,.94);--glass-border:rgba(16,24,40,.10);--glass-rim:rgba(255,255,255,.72);
  --overlay-border:#d1d1d6;
  --radius:9px;--radius-lg:14px;--radius-pill:999px;
  --z-extension-overlay:2147483647;--z-extension-video:2147483646;
}
`

// 深色使用青蓝色强调与深色按钮文字；浅色使用蓝色与白字。
// *-ink 用于低透明度强调底色上的文字，control-border 与装饰分隔线分开，
// 两套主题的文字、交互边界与悬停对比度都由 theme.test.ts 守卫。

/**
 * Base primitives shared by popup and in-page panels.
 *
 * 悬停只改变颜色，保持紧凑列表里的按钮位置稳定；按压给一次短缩放。
 */
export const THEME_BASE_CSS = `
.hlsd-button{display:inline-flex;align-items:center;justify-content:center;gap:6px;height:32px;padding:0 12px;border:1px solid transparent;border-radius:var(--radius);background:var(--surface-3);color:var(--text);cursor:pointer;font:600 13px/1 -apple-system,BlinkMacSystemFont,"Segoe UI Variable Text","Segoe UI","Microsoft YaHei UI",system-ui,sans-serif;letter-spacing:0;white-space:nowrap;transition:background-color .16s ease,color .16s ease,border-color .16s ease,box-shadow .16s ease,transform .12s ease}
.hlsd-button:hover:not(:disabled){background:color-mix(in srgb,var(--primary) 12%,var(--surface-3))}
.hlsd-button:active:not(:disabled){transform:scale(.975)}.hlsd-button.primary:active:not(:disabled){background:var(--primary-pressed)}.hlsd-button.subtle:active:not(:disabled){background:var(--surface-3)}
.hlsd-button:disabled{opacity:.45;cursor:default}
.hlsd-button.busy:disabled{opacity:1;cursor:progress}
.hlsd-button.primary{background:var(--primary);color:var(--on-primary);box-shadow:inset 0 1px 0 rgba(255,255,255,.22),0 1px 2px var(--shadow),0 4px 12px color-mix(in srgb,var(--primary) 26%,transparent)}
.hlsd-button.primary:hover:not(:disabled){background:var(--primary-hover);box-shadow:inset 0 1px 0 rgba(255,255,255,.26),0 2px 6px var(--shadow),0 6px 16px color-mix(in srgb,var(--primary) 30%,transparent)}
.hlsd-button.subtle{background:transparent;color:var(--muted)}
.hlsd-button.subtle:hover:not(:disabled){background:var(--surface-hover);color:var(--text)}
.hlsd-button.active{background:color-mix(in srgb,var(--green) 16%,var(--surface-3));color:var(--green-ink);border-color:color-mix(in srgb,var(--green) 36%,transparent)}
.hlsd-button.active:hover:not(:disabled){background:color-mix(in srgb,var(--green) 22%,var(--surface-3))}
.hlsd-button:focus-visible{outline:2px solid var(--focus-ring);outline-offset:2px}
.hlsd-icon{display:inline-flex;align-items:center;justify-content:center;width:15px;height:15px;flex:none}
.hlsd-icon svg{display:block;width:100%;height:100%;fill:none;stroke:currentColor;stroke-linecap:round;stroke-linejoin:round;stroke-width:1.8}
.hlsd-button.primary .hlsd-icon{width:14px;height:14px}
.hlsd-button.busy .hlsd-icon{animation:hlsd-spin .8s linear infinite}
@keyframes hlsd-spin{to{transform:rotate(360deg)}}
.hlsd-select{height:30px;border:1px solid var(--control-border);border-radius:var(--radius);background:var(--surface-2);color:var(--text);font:12.5px -apple-system,BlinkMacSystemFont,"Segoe UI Variable Text","Segoe UI",system-ui,sans-serif;-webkit-appearance:none;appearance:none;padding:0 26px 0 9px;background-image:linear-gradient(45deg,transparent calc(50% - .75px),var(--muted) calc(50% - .75px),var(--muted) calc(50% + .75px),transparent calc(50% + .75px)),linear-gradient(135deg,transparent calc(50% - .75px),var(--muted) calc(50% - .75px),var(--muted) calc(50% + .75px),transparent calc(50% + .75px));background-position:calc(100% - 16px) 55%,calc(100% - 11px) 55%;background-size:5px 5px;background-repeat:no-repeat;cursor:pointer;text-overflow:ellipsis;transition:border-color .14s ease,background-color .14s ease}
.hlsd-select:hover:not(:disabled){border-color:var(--primary);background-color:var(--surface)}
.hlsd-select:disabled{opacity:.55;cursor:default}
.hlsd-select option{background:var(--surface);color:var(--text)}
.hlsd-badge{display:inline-grid;place-items:center;min-width:20px;height:20px;padding:0 7px;border-radius:var(--radius-pill);background:color-mix(in srgb,var(--primary) 20%,var(--surface-2));color:var(--primary-ink);font:700 11.5px -apple-system,BlinkMacSystemFont,"Segoe UI Variable Text","Segoe UI",system-ui,sans-serif;font-variant-numeric:tabular-nums}
`

export function resolveTheme(preference: ThemePreference, systemDark: boolean): ResolvedTheme {
  if (preference === 'dark' || preference === 'light') return preference
  return systemDark ? 'dark' : 'light'
}

export function normalizeThemePreference(value: unknown): ThemePreference {
  return value === 'dark' || value === 'light' ? value : 'auto'
}

export function readCachedResolvedTheme(
  storage?: Pick<Storage, 'getItem'> | null,
): ResolvedTheme | null {
  try {
    const target = storage === undefined ? globalThis.localStorage : storage
    if (!target || typeof target.getItem !== 'function') return null
    const cached = target.getItem(RESOLVED_THEME_STORAGE_KEY)
    return cached === 'dark' || cached === 'light' ? cached : null
  } catch {
    return null
  }
}

export function writeCachedResolvedTheme(
  resolved: ResolvedTheme,
  storage?: Pick<Storage, 'setItem'> | null,
): void {
  try {
    const target = storage === undefined ? globalThis.localStorage : storage
    if (!target || typeof target.setItem !== 'function') return
    target.setItem(RESOLVED_THEME_STORAGE_KEY, resolved)
  } catch {
    // Sandboxed frames or disabled Web Storage fall back to async storage.local.
  }
}

/**
 * Stamp the resolved theme on a surface root and keep it in sync with the
 * system scheme while the preference is 'auto'. Returns a cleanup function.
 */
export function applyTheme(
  root: HTMLElement,
  preference: ThemePreference,
  matchMediaFn: (query: string) => MediaQueryList = query => window.matchMedia(query),
  onResolve?: (resolved: ResolvedTheme) => void,
): () => void {
  const media = matchMediaFn('(prefers-color-scheme: dark)')
  const stamp = () => {
    const resolved = resolveTheme(preference, media.matches)
    root.setAttribute('data-hlsd-theme', resolved)
    onResolve?.(resolved)
  }
  stamp()
  if (preference !== 'auto') return () => {}
  media.addEventListener('change', stamp)
  return () => media.removeEventListener('change', stamp)
}
