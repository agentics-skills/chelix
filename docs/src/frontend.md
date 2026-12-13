# Frontend Architecture

The chelix web UI is a TypeScript single-page application built with
[Preact](https://preactjs.com/) and [Vite](https://vite.dev/).

## Directory Layout

```
crates/web/
├── ui/                          # TypeScript source & tooling
│   ├── src/                     # Application source
│   │   ├── app.tsx              # Main entry point
│   │   ├── tool-lifecycle.ts    # Tool invocation reducer and wire guards
│   │   ├── tool-permission.ts   # Session auto/moderated toolbar, tool-card gates, deny-feedback dialog
│   │   ├── a2ui-renderer.ts     # Official A2UI Lit chat renderer
│   │   ├── login-app.tsx        # Login page entry
│   │   ├── onboarding-app.tsx   # Onboarding wizard entry
│   │   ├── types/               # Shared type definitions
│   │   ├── stores/              # Preact Signal stores
│   │   ├── components/          # Reusable Preact components
│   │   │   └── forms/           # Form field & layout components
│   │   ├── pages/               # Page components
│   │   │   ├── sections/        # Settings page sections
│   │   │   ├── channels/        # Channel modal sub-components
│   │   │   └── chat/            # Chat page sub-modules
│   │   ├── providers/           # Provider setup sub-modules
│   │   ├── sessions/            # Session management sub-modules
│   │   ├── onboarding/          # Onboarding step components
│   │   ├── ws/                  # WebSocket handler sub-modules
│   │   ├── hooks/               # Custom Preact hooks
│   │   └── locales/             # i18n translations (en, fr, zh)
│   ├── vite.config.ts           # Vite build configuration
│   ├── tsconfig.json            # TypeScript strict config
│   └── package.json             # Dependencies & scripts
├── src/
│   ├── assets/                  # Served static assets
│   │   ├── dist/                # Generated Vite build output (ignored)
│   │   ├── css/                 # Stylesheets (Tailwind + custom)
│   │   ├── js/                  # Share page
│   │   ├── icons/               # Favicons & PWA icons
│   │   └── sw.js                # Service worker
│   └── templates/               # Askama HTML templates
```

## Build Pipeline

### TypeScript → JavaScript (Vite)

Source files in `ui/src/` are compiled and bundled by Vite into
`src/assets/dist/`. Three entry points produce three bundles:

- `dist/main.js` — main app (chat, settings, all pages)
- `dist/login.js` — login page
- `dist/onboarding.js` — onboarding wizard

```bash
cd crates/web/ui
npm run build          # Production build → ../src/assets/dist/
npm run dev            # Watch mode (rebuilds on file changes)
```

The generated `dist/` output is ignored by Git. Run the production build before
packaging or serving changes to the TypeScript frontend.

### CSS (Tailwind)

Tailwind CSS is built separately from the TypeScript pipeline:

```bash
cd crates/web/ui
npm run build:css      # input.css → ../src/assets/css/style.css
npm run watch:css      # Watch mode
```

The output `style.css` is committed unminified (one rule per line) so diffs
merge cleanly.

### Service Worker

The service worker is built from TypeScript via esbuild:

```bash
cd crates/web/ui
npm run build:sw       # src/sw.ts → ../src/assets/sw.js
```

### Full Build

```bash
cd crates/web/ui
npm run build:all      # Vite + Tailwind + service worker
```

## Technology Stack

| Layer               | Technology                                                      |
| ------------------- | --------------------------------------------------------------- |
| UI framework        | [Preact](https://preactjs.com/) (lightweight React alternative) |
| Generative UI       | [A2UI](https://a2ui.org/) v0.9.1 with the official Lit renderer |
| Templating          | JSX with typed Props interfaces                                 |
| State management    | [Preact Signals](https://preactjs.com/guide/v10/signals/)       |
| Build tool          | [Vite](https://vite.dev/) with `@preact/preset-vite`            |
| Type checking       | TypeScript strict mode (`tsc --noEmit`)                         |
| Linting/formatting  | [Biome](https://biomejs.dev/)                                   |
| CSS                 | [Tailwind CSS](https://tailwindcss.com/) v4                     |
| i18n                | [i18next](https://www.i18next.com/) (en, fr, zh)                |
| Charts              | [uPlot](https://github.com/leeoniya/uPlot)                      |
| Terminal            | [xterm.js](https://xtermjs.org/)                                |
| Syntax highlighting | [Shiki](https://shiki.style/) (bundled, lazy-loaded)            |

## Session Sidebar

`components/SessionList.tsx` renders each session with a title and a summary of
up to two lines each. The title uses one line when its text, message-count badge
and time fit together; otherwise it uses two lines. The status icon and archive
mark sit on the first title line; the count badge and time occupy the right end
of the last title line. Both title lines start at the same position. The count
badge is 0.7rem tall, matching the time's font size, with 8.5px digits. The
title-to-count and count-to-time gaps are 2px. The agent chip sits at the start
of the summary's first line, followed by the preview and fork/worktree/project
metadata. The second summary line starts beneath the chip. Title and summary
text wrap at character boundaries and are truncated with an ellipsis at the end
of the available second line, with full titles, previews and metadata available
on hover.
Times use the 24-hour `h23` cycle, including `00:16` at midnight.
Icons identify the session type (cron, channel or chat) at every tree level.
Rows have 2px of left padding after the 3px selection border, with a 2px gap
between the icon and title. The summary aligns with the title.

Session row heights follow their content, with 4px vertical padding on desktop
and 5px on mobile. Each child level adds
12px of indentation: the guide starts at the parent icon's centre, with a 4px
elbow reaching the child icon. The 1px guides use `#5a606b`; the last child's
incoming guide ends at its elbow. Ancestor guides continue through nested
branches, and a divider appears after the final descendant of each root group.

The search field and new-session button are 28px tall. The **Archive** checkbox
sits beside the Sessions and Cron tabs and is shown on the Sessions tab. Panel
styles are defined in `src/assets/css/layout.css`, with the mobile row spacing
in `src/assets/css/mobile.css`.

## Provider Segment and Keyed Rendering

`UiHistoryEngine` supplies semantic snapshots to both history pages and live
subscriptions. The frontend contract is in `src/types/ui-history.ts`.

- **Message identity**: `id`, immutable `position`, and `revision` identify each
  snapshot within a session `generation`.
- **Provider items**: segment/item IDs and item positions originate in Rust;
  `provider-segment-reducer.ts` renders reasoning from those ordered items.
- **One disclosure per segment**: `session-render.ts` keeps a retained
  assistant's reasoning disclosure while updating its text body. Each rendered
  `active` snapshot opens it with the `Thinking` summary; manually closing it while
  active lasts only until the next revision. The first non-active render, whether
  it follows an active revision or creates a node from a terminal baseline,
  renders it closed with the `Reasoning` summary. Later non-active revisions
  preserve the user's current open state while the keyed DOM node is retained. A
  session or generation reset creates a new node and reapplies the baseline rule.
  Non-active covers every terminal segment outcome: `completed`, `incomplete`,
  `failed`, `cancelled`, and `transport_error`.
- **Keyed DOM**: each history container has `data-message-id`; reconciliation
  orders containers by snapshot position and updates only newer revisions.
- **Authoritative counts**: accepted pages and batches supply `totalMessages`.
  Text and voice pending sends have UUID correlation and separate pending DOM.

`sessions/history-subscription.ts` obtains a subscribed snapshot baseline and
buffers early `ui_history` events. Generation changes replace the window;
revision gaps request another baseline. The server isolates slow listeners in
per-client tasks and can send a replacement snapshot of the selected range.
Live events immediately update the history cache, context budget, and history
state. Each subscription schedules one animation-frame reconciliation, which
reads the latest cache. Invalidating or replacing the subscription cancels its
pending frame.

The status-line context-budget percentage is driven directly by received tool
lifecycle snapshots. An accepted live batch applies the newest budget source by
`(position, revision)` before history reconciliation. A page baseline contributes
a budget source only when it reaches the session tail (`hasNewer === false`), so
an older pagination or search range cannot replace a newer value. Budget metadata
from an early delta remains in memory across baseline buffering and a replacement
subscription caused by buffer overflow. Switching sessions clears the previous
percentage. Percentage calculation follows
[Context-budget metadata](compaction.md#context-budget-metadata).

`stores/session-history-cache.ts` keeps one in-memory session window, bounded
by 240 messages and 12 MiB of serialized snapshots with a one-message minimum.
Bidirectional pagination evicts the opposite edge and preserves the reading
viewport. Session selection, history, composer recall, and search context are
held in memory; server session lists determine session availability. Search
loads the exact hit's ID and generation before highlighting it.

## Type Safety

The codebase enforces strict TypeScript with zero tolerance for `any`:

- **`tsc --noEmit`** runs in CI and local-validate (must pass with 0 errors)
- **107 typed RPC methods** via `RpcMethodMap` — calling
  `sendRpc("models.list", {})` infers the response type as `ModelInfo[]`
- **28 WebSocket events** via `WsEventName` enum with typed payload
  discriminated unions
- **`ChannelType` enum** for channel type comparisons (no raw strings)
- **`targetValue(e)` / `targetChecked(e)`** helpers eliminate
  `(e.target as HTMLInputElement).value` casts

## Tool invocation lifecycle

Tool invocations use one discriminated WebSocket and history contract declared
in `src/types/ws-events.ts`. Every event has `toolCallId`, `toolName`, `sequence`,
`emittedAtMs`, and one of these stages:

```text
created
input_streaming
input_ready
waiting_for_execution
executing
execution_progress
result_ready
completed
rejected
cancelled
```

`src/tool-lifecycle.ts` validates the lifecycle contract. The server engine
accumulates input fragments and sends `accumulatedArguments` alongside the
latest lifecycle stage. Snapshot metadata includes `runId`, `assistantId`,
and received context budget. Reconnecting during argument
streaming uses this same accumulated snapshot.

One rendering path in `src/ws/tool-helpers.ts` applies those snapshots to tool
cards:

- `created` creates the live invocation bubble before arguments are complete;
- `input_streaming` updates the displayed accumulated JSON input;
- `input_ready` replaces it with decoded arguments; `assistantId` links the
  tool snapshot to its owning assistant;
- waiting, execution, and progress stages update the same card;
- terminal stages render success, rejection, failure, or cancellation; lifecycle
  results remain strings on the wire and are JSON-decoded only when structured
  presentation needs object fields.

After argument streaming finishes, `sub_agent` replaces the JSON preview in its
card header with `components/SubAgentToolBubble.tsx`. The action name and service
fields form a compact, wrapping metadata row. The payload's `message` and `task`
strings render below it as Markdown with Shiki code-block highlighting.
Each code-block badge includes a copy icon for the block's text. A floating
copy icon at the upper right copies the original `message` or `task` Markdown.
Code blocks wrap long lines to the available width while preserving whitespace.
Ordered-list numbers occupy a shared text column and are included in text selections.

`components/MarkdownBody.tsx` supplies this Markdown rendering for sub-agent
inputs, assistant text, and user message text, including text accompanying audio.
Its text-dependent layout effect formats ordered lists, prepares code-copy badges, and requests
Shiki highlighting during streaming and history pagination. Code uses 0.68rem
and code-copy badges use 0.56rem; the sub-agent container uses the assistant
bubble's background, border, body font, 0.9rem font size, and 1.6 line height.
Sub-agent metadata uses 0.62rem and its message/task copy buttons use 0.56rem.
Each Markdown body retains its current code nodes by language and original
source text, reusing completed highlighting for matching blocks on the next
render. Effect cleanup aborts pending highlighting through an `AbortSignal` and
disposes copy controls. `components/MessageMarkdown.tsx` tracks assistant and user
message mounts and unmounts them when messages are replaced or removed, the chat
view is reset, or the chat page is torn down. Pending user messages release their
mounts when rejected or cleared.

User messages in the conversation share the assistant's background, border, and
Markdown formatting. Text sent with images or documents and text accompanying
audio use the same Markdown body. Copy and Delete controls form a horizontal
action bar at the bottom of the message, after attachments and channel metadata.
Copy uses the original message text; Delete truncates the session from the
selected message.

After argument streaming finishes, `edit_file` and `multiedit_file` use
`components/EditFileToolBubble.tsx` in the card header. Their containers share
the sub-agent bubble's styling. `components/ToolBubbleParts.tsx` supplies the
metadata rows and floating Markdown copy controls for both kinds of bubble.
Root parameters such as `filePath` appear in the top metadata row. Each `edit`
or indexed `edits[i]` has a compact label and its own metadata row, including
an explicitly supplied `replaceAll` value, followed by a fenced `diff` block
rendered through `MarkdownBody`. Batch blocks follow the input array order.

Each `oldString` line receives a `-` prefix and each `newString` line receives
a `+` prefix. CRLF and CR become LF for Markdown; spaces and empty segments
are preserved, including the final empty segment after a trailing newline,
which appears as a prefix-only line. An empty string contributes zero lines;
an operation with two empty strings produces an empty diff block. Values
that cannot be split into operations with string `oldString` and `newString`
fields appear in full in the top metadata row, under `edit` or `edits[i]`.
An empty `edits` array or a non-array `edits` value appears there as `edits`.

Each diff badge copies its block's text. The floating `Copy edit` or `Copy edits`
button copies the fenced blocks joined by a blank line. Markdown highlighting
and copy-control cleanup use the shared components; edit-bubble mounts are
released on history eviction, chat reset, and chat-page teardown.

After argument streaming finishes, `overwrite_file` uses
`components/OverwriteFileToolBubble.tsx` in the card header with the same
container styling and shared metadata and copy controls as the sub-agent bubble.
`filePath` and other parameters appear in the metadata row; string `content`
appears as one fenced code block through `MarkdownBody`, including empty content.
A non-string `content` value appears in the metadata row.

`ToolBubbleParts.tsx` supplies `fileLanguage` to the overwrite and memory-save
input bubbles. It determines the code language from the lowercased basename of
the supplied path (`filePath` for overwrite, `file` for memory-save):
special filenames take precedence over Shiki language IDs and aliases, followed
by special extensions and the final extension's Shiki ID or alias. Special
filenames include `Containerfile`, `GNUmakefile`, `Justfile`, `CMakeLists.txt`,
`.env`, `.bashrc`, `.bash_profile`, and `.zshrc`. Special extensions cover C and
C++ headers and source (`h`, `cc`, `cxx`, `hpp`, `hh`, `hxx`), HTML (`htm`), XML
(`svg`, `xsd`), and dotenv (`env`). Unrecognized paths use `text`. The backtick
fence is at least three characters long and longer than every backtick sequence
in the content. This body selects `asciiTables={false}` so ASCII tables and
placeholder strings remain literal code. Markdown normalizes CRLF and CR to LF.

The floating `Copy content` control copies the original file content. The code
badge copies the rendered block's text and uses the shared Shiki highlighting
and copy-control cleanup. Overwrite-bubble mounts are released on history
eviction, chat reset, and chat-page teardown.

After argument streaming finishes, `memory_save` uses
`components/MemorySaveToolBubble.tsx` in the card header with the same container
styling and shared metadata and copy controls as the overwrite and sub-agent
bubbles. All parameters other than a string `content` appear in the metadata row
in input entry order, including supplied `file` and `append` values. A non-string
`content` value appears in metadata. String `content`, including an empty string,
appears as one fenced code block through `MarkdownBody` with `asciiTables={false}`.
A string `file` selects the language through `fileLanguage`; an omitted or
non-string `file` selects `markdown`, matching the tool's default Markdown targets.

The floating `Copy content` control copies the original memory content. The code
badge copies the rendered block's text. Highlighting and copy-control cleanup use
`MarkdownBody`. Memory-save mounts are released on history eviction, chat reset,
and chat-page teardown.

After argument streaming finishes, `execute_command` uses
`components/ExecuteCommandInputBubble.tsx` in the card header with the sub-agent
bubble's styling and shared metadata and copy controls. All parameters other
than a string `command` appear in the compact, wrapping metadata row in input
entry order. String `command` appears as one fenced `shell` block through
`MarkdownBody`, including an empty command. A non-string `command` appears in
metadata.

`ToolBubbleParts.tsx` supplies `fencedContent` to the command, overwrite, and
memory-save input bubbles. Its backtick fence is at least three characters long and longer
than every backtick sequence in the source text. The command body selects
`asciiTables={false}` to preserve literal code. The floating `Copy command`
control copies the original command; the code badge copies the rendered block's
text. Shiki highlighting and copy-control cleanup use `MarkdownBody`. Command
input mounts are released on history eviction, chat reset, and chat-page teardown.

Command previews retain their `code.command-cmd` nodes. The application starts
an independent command-highlighting worker during startup. A new node receives
its initial Shiki markup on the main thread; subsequent changes enter a FIFO
queue with one active job and the latest pending text for each node. The last
completed markup remains visible until the next result is applied. The worker
uses the JavaScript RegExp engine, the bash grammar, and the github-light/github-dark themes.
Vite emits its module worker and imports relative to the versioned asset bundle.

Main highlighter initialization and grammar-load promises retain their results,
including failures. A failed Markdown code element is marked for its lifetime;
other elements continue their own decoration. Command-preview failures stop its
worker and replace active, pending, initial, and newly requested previews with
an explicit syntax-highlighting error. Idle previews retain their last completed
markup until their next request. Each Error object is reported once in the
console and an error toast.

Permission toolbar updates validate the successful `sessions.patch` payload and
merge its mode, type, and version into the session's current metadata. The
session's version check retains newer state when a response is stale. The
toolbar then reads the current active session.

`src/tool-permission.ts` puts approve, deny, and skip on the active invocation
card while a moderated/manual permission is pending. Deny opens the Deny tool
call dialog. The feedback field fills the height between the title and the
CANCEL/SEND row and shows its scrollbar when the text is taller than that area.
At widths up to 767px the dialog occupies a full-width bottom sheet, like the
session Terminal window. SEND calls `tool.permission.resolve` with decision
`deny` and feedback equal to the field value after trimming the ends. That trim
keeps internal line breaks. SEND stays disabled while the trim is empty. CANCEL
and a backdrop click close the dialog without a decision. The raw field value is
kept in one UI variable until that same value is sent successfully or the active
session key changes. A field length of 0 leaves that variable unset. Opening the
dialog again with the same active session key copies the saved value back into
the field. Changing the active session key, including leaving no session
selected, drops the variable and closes the dialog. A failed SEND leaves the
open dialog, the field text, and the variable. The card shows the
denial text with those line breaks.

Execution progress is backend-authored. `src/ws/tool-helpers.ts` uses the
snapshot's lifecycle stage for tool rendering and terminal attachment.

History loading and live revisions share `session-render.ts`. A tool's
`presentation.document` can replace its ordinary card with text, Markdown, or
a diff. The backend lifecycle hook `AgentTool::ui_presentation` supplies this
representation separately from provider arguments and results. Checkpoint and
error presentations use the same addressable presentation contract.

`ws/chat-handlers.ts` updates run, queue, voice, and compaction status.
Conversation content and counts are applied by the semantic history reducer.

## Shared Component Library

Reusable components in `components/forms/`:

- **Form fields**: `TextField`, `TextAreaField`, `SelectField`, `CheckboxField`
- **Layout**: `SectionHeading`, `SubHeading`, `SettingsCard`, `DangerZone`
- **Lists**: `ListItem`, `Badge`, `EmptyState`, `Loading`, `CopyButton`
- **Navigation**: `TabBar`
- **State**: `useSaveState()` hook, `SaveButton`, `StatusMessage`

## Asset Serving

The Rust `chelix-web` crate serves UI assets only from bytes embedded
by `include_dir!`. A missing asset is a 404.

HTML templates are rendered by [Askama](https://github.com/djc/askama) with
server-injected data (`window.__CHELIX__`, the "gon" pattern).

## A2UI chat surfaces

`src/a2ui-renderer.ts` owns the official A2UI Lit `MessageProcessor`, surface
mounting, standard action validation, and card lifecycle. Live tool events use
the same module as persisted history reconstruction. Active surfaces submit
actions through the typed `a2ui.action` RPC; completed and restored surfaces
are read-only.

See [Generative UI with A2UI](a2ui.md) for the supported protocol profile,
agent tool contract, routing checks, persistence, and troubleshooting.

## Development Workflow

After changing TypeScript source files:

```bash
cd crates/web/ui

# 1. Type check
npx tsc --noEmit

# 2. Lint and format
biome check --write src/

# 3. Build (commits dist/ output)
npm run build
```

For CSS changes, also run `npm run build:css` and commit `style.css`.
