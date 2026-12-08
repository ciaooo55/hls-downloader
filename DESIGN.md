# HLS Downloader 10.1.0 design contract

## Product structure

The current 10.1.0 development changes have not been released. Keep one current implementation and data format; do not add compatibility for retired versions or hypothetical future consumers. Split implementation by concrete responsibility, reuse existing project or library code, and remove replaced paths and their obsolete tests. Runtime recovery for current downloads and differences between supported servers or operating systems are current requirements.

Downloading is the primary workflow. Playback, watching while downloading and casting support the same resource or download task. Task actions reuse its identity, authentication and available local media instead of requiring a second download setup. Playback and receiver controls have independent lifecycles; closing or failing either leaves the transfer running. Device discovery and preview decoding start when requested.

The Rust + Slint presenter is the main workbench. Rust Core is the only task, transfer and database owner. WXT is the only browser integration. The same presenter process also owns the latency-sensitive confirmation, progress and completion windows, while secondary tool/settings dialogs are allocated lazily on demand.

## Workbench geometry

- Native Windows caption bar with seamless DWM dark/light caption theme, paired with a compact responsive top command bar and recessed `Ctrl+F` search input.
- Full-height queue/category sidebar (`vertical-stretch: 1`) with a compact bottom transfer telemetry card, virtualized task table with interactive draggable scrollbar (`ScrollCue`) and queue drag-insertion indicator, and a collapsible non-modal right-side Task Inspector (`Alt+I` docked at `>= 900px`, responsive overlay below `900px`).
- Responsive column priority keeps `速度` visible down to `650px` table width so live transfer speed remains visible while the right-side Task Inspector is open.
- Keyboard shortcuts: `Ctrl+F` (search), `Ctrl+,` (settings), `Alt+I` (toggle inspector), `Enter` (task details), and `Space` (pause/resume selected task).
- Minimum logical window size `560x360`; narrow task lists use two-line rows and the sidebar collapses below `800px`. Desktop DPI behavior must be checked on the actual Windows build.
- Long labels, translated text and bottom actions must remain visible without mid-character clipping.

## Visual system

The native Slint UI uses Cupertino controls and shared application tokens for the workbench, confirmation, progress, completion and auxiliary windows. The browser extension keeps its own theme tokens and browser layout.

- Shared surface, text, status and accent tokens define native light/dark appearance. Accent text and filled buttons use separate tokens; views reference those tokens rather than duplicating palette values.
- Text and interactive state contrast target WCAG AA. Historical screenshots do not establish contrast or DPI compliance for later source changes.
- Secondary OS-framed dialogs rely directly on the native Windows titlebar without duplicating a second inner title banner.
- Non-activating `ProgressWindow` anchors near the bottom-right work area when the main workbench is closed and stays suppressed while the main workbench is visibly open; `ConfirmWindow` adapts its visible copy (`保存已接收文件` / `保存文件`) for already-received browser `POST`/`Blob` payloads while keeping Win32 window and button geometry contracts intact.
- Tokens live in `native_ui/ui/theme.slint` (`Tokens`) and `extension/lib/theme.ts` (`THEME_TOKENS_CSS`); never hard-code colours in views.
- Vector icons, contextual tooltips, focus rings and reduced-motion support.
- Hover, press, selection and status transitions must not shift layout.

## Interaction contract

Task selection supports Ctrl, Shift, select-all, keyboard navigation, capability-filtered secondary-click menus and visual drag ordering. Every action maps to a structured Core command and observable success/error result. Internal protocol or implementation names never appear in product copy.

Local playback opens in a separate, resizable player window. Closing it stops playback while downloads continue. Casting and TVBox controls remain separate. Both the task menu and the tools menu use the focused eligible task from the current selection as the casting source. Without an eligible selection, the tools menu opens source selection.

## Release contract

Formal publication requires the canonical contract, source-bound evidence, real transfer, presenter latency, UI Automation, performance and clean-machine installation gates. Unsigned prereleases explicitly state their tested scope and exclusions; they do not imply all formal gates passed. Publication requires operator authorization. Historical UI and behavior references are read from Git tags, not copied source trees.
