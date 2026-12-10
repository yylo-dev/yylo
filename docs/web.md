# YYLO Web

Use Node 22.13 or newer with built-in SQLite. One loopback listener serves
all projects. From a source checkout, run `npm run build` in `juno-code`
and substitute `./dist/bin/yylo.sh` for `yylo` (also available as `yy`).

| Command | Result |
| --- | --- |
| `yylo web enable` | Start in the background |
| `yylo web status` | Check the address and password file |
| `yylo web disable` | Stop HTTP and native agents. Existing tmux sessions survive. |
| `yylo web serve` | Run in the foreground |

Open [YYLO Web](http://127.0.0.1:4876). Sign in with `PASSWORD` from
`~/.yylo/web/.env`. For a generated password, paste its value or the entire
`PASSWORD=…` line into the empty field. For custom passwords, enter only the
value. Use **Show** to check it privately. Restart after changing it. Sign in again after a restart
or one day. Set `YYLO_WEB_PORT` consistently for another port. Only one
server may own a data directory. For a separate instance, set both a different
port and a private `YYLO_WEB_HOME` before running any of the commands.

**Only give trusted users access.** They can register local folders and run
commands as the server account. The selected working directory provides
context, not containment. Use a restricted account or sandbox when needed.

## Start a native conversation

Install and sign in to the backend on the computer running YYLO. Confirm
that its executable is on the server's PATH. Restart the listener after
changing the environment, once any active turns have finished.

| Backend | Setup | Optional executable override |
| --- | --- | --- |
| Pi | Install and sign in to Pi. Install the separate `pi-acp` adapter by svkozak, for example with `npm install -g pi-acp@0.0.35`. Make sure both `pi` and `pi-acp` resolve. | `YYLO_PI_ACP_BIN` points to the adapter |
| Antigravity | Install the [Antigravity CLI](https://antigravity.google/docs/changelog/) with ACP support. Run `agy acp --login`. | `YYLO_ANTIGRAVITY_BIN` points to `agy`. YYLO supplies the `acp` argument. |

Each new native agent reads the selected project's YYLO environment into its
own child process. Project values override inherited variables. Ordinary projects
load `.env.yylo` then the configured `envFilePath` when present. Metadata
controllers use their authorized profile binding or a protected controller
`.env.yylo` (regular file, mode 0600). No project files are initialized.
Keep project credentials out of the listener's shell environment because
inherited variables are available to every child. After changing credentials,
close the idle agent in session details and reconnect with **Models**.

Executable overrides come from the listener environment and take a single
executable path without shell arguments. The initial
integration was exercised with Pi 1.6.1, pi-acp 0.0.35 and agy 1.5.24.
Capabilities can vary across versions.

1. Choose **Add project** to name an existing absolute folder. Save the same
   folder under another name to rename it.
2. Open the project and agent picker. Choose **Native · ACP**, a project,
   and Pi or Antigravity. Start a new chat to change backend or project.
3. Send immediately with the agent default, or choose **Models**
   to start the selected agent in the trusted project without sending your draft.
   If it offers models, choose one in the composer before sending. **Cancel**
   stops setup. Leaving a connected chat keeps it available in the sidebar.
   Cmd+Enter or Ctrl+Enter sends at every width. Plain Enter sends on desktop
   and inserts a line in narrow windows. Shift+Enter inserts a line everywhere.
   Expand tool rows to inspect reported inputs, results and file changes.
   Open truncated data one part at a time. Model choices and usage appear
   only when supplied. Select an available model for the next turn.
   Expand **Usage** for details. Select a local file label to inspect or copy
   the path. This does not open the file or grant access to it.
4. Review any permission request before deciding. YYLO offers supported
   one-time choices and cancellation. Unanswered requests expire after two
   minutes. **Agents can execute tools without issuing an ACP request.**
   Configure the provider's own permissions before starting.
5. Use **Stop** to request cancellation. Check the workspace for partial
   changes. Cancellation cannot undo a completed operation. Send another
   prompt when the current turn ends.

The server launches one stdio agent per live native chat. Its TypeScript ACP
client uses the official SDK. The browser follows ordered SQLite events via
authenticated HTTP long polling. Closing a tab leaves the agent running.
Reopen the chat to see saved output and outstanding decisions. Scrolling back
can pause live display. Use the history controls to return to the latest page.

## Voice messages in native Antigravity chats

Select the microphone in the composer and grant microphone access when your
browser asks. Stop recording to listen, add an optional text message, then
choose **Send** or **Discard**. The browser stops at one minute or when you
hide the tab. Stopping never sends. Switching chats or reloading discards an
unsent recording.

Recording requires a secure browser context such as localhost and MediaRecorder
with WebM/Opus or MP4 support. The server limits each clip to 2 MiB and checks
its declared duration and container signature. It does not decode audio.
Antigravity must advertise audio in ACP. The selected model must also accept
audio. Pi and terminal chats do not offer recording.

Sending gives the original audio to Antigravity over ACP. YYLO does not use a
separate transcription service. Sent clips stay in the local web SQLite
database alongside your history. Anyone signed in to that web server can play
them. Closing an agent or letting it sleep does not erase recordings.

After building, run `node scripts/test-web-voice.mjs` to exercise recording,
playback and permissions with Chromium's synthetic microphone and a local ACP
fixture. No physical microphone or provider account is required.

## Project shortcuts

Choosing a project or conversation moves that project to the top across devices
using this server. Background replies do not change project order. The **+**
beside a project opens a draft with its last agent and mode, including full
shell if previously selected. Check the composer before sending. Use the global
new conversation button to change mode. Recent chat times show elapsed time
for seven days. Hover over a time for the exact local date and time.

## History and recovery

- **Saved or disconnected.** Sending a new prompt attempts to resume or load
  the provider session when supported. If restoration fails, start a new chat.
  A server restart interrupts running turns. Verify the result before retrying.
  YYLO never resends an interrupted prompt automatically.
- **Too many live agents.** Use **Close idle agent** in session details.
  History stays available. The server allows 32 live native chats and releases
  agents after 10 idle minutes following a completed turn or model discovery.
  Set `YYLO_WEB_ACP_IDLE_SECONDS` on the server to an integer from 0 to 86400
  (0 releases immediately). Viewing history does not extend the timer.
  On POSIX the server signals the agent process group, escalating after 1.5
  seconds. Independently detached processes can survive. Sleeping chats retain
  the provider session ID and last advertised models. Sending wakes the agent
  through its advertised restore method and checks the model again. Providers
  without restore need a new chat. A running turn times out after two hours.
- **Missing executable or failed request.** Check the server environment,
  project access, backend sign-in and model availability. Run the backend
  directly in a trusted folder to diagnose provider errors.
- **Large outputs.** Native replay reads up to 100 events per page. Large
  details are stored separately in chunks. An oversized protocol frame
  (32 MiB limit) or excessive turn output (64 MiB update budget) can end a
  session. Check the provider and workspace for anything beyond saved output.
- **Private data.** Transcripts, tool inputs and outputs may contain secrets.
  Protect the entire web directory, including `sessions.sqlite`, its sidecars
  and the password file. Stop the server before backing it up. History grows
  with use. The sidebar searches project and session metadata. Native event
  bodies are outside this search.

## Terminal modes and imported conversations

Install tmux for **Simple** YYLO prompts or an **Advanced** persistent shell.
These modes remain available in a new chat if a native adapter is unavailable.
Inspect terminal sessions with `tmux -L yylo-web ls` and
`tmux -L yylo-web attach -t SESSION`. Only terminal modes sample bounded
scrollback. Output between samples may be missing.

Sign-in and Refresh import standard Pi history from
`PI_CODING_AGENT_DIR/sessions` (default `~/.pi/agent/sessions`). Imported
history is separate from a native ACP session. Existing web JSON files are
imported without deletion. Where available, Copy context starts a new chat
using the last 24,000 characters. Fork Pi branches an imported Pi session.
Reported imported Pi costs can include inherited context.

## iPhone

The listener binds only to IPv4 loopback. A phone needs a separately configured
private connection to the Mac. Once reachable in Safari, use Share and Add to
Home Screen. No public tunnel or offline access is included.

## Reproduce the browser performance check

From a source checkout on macOS or Linux, use Node 22 and run in `juno-code`:

```sh
npm ci
npm run build
./node_modules/.bin/playwright-core install chromium --only-shell
node scripts/test-web-composer.mjs
npm run test:web-acp-performance
```

The composer check exercises keyboard shortcuts, pre-prompt model discovery,
streaming Markdown and local file labels. Set `YY_WEB_SCREENSHOTS` to an existing
output directory to capture narrow and desktop PNGs. The performance script starts the built server on a temporary port with a fresh home,
headless Chromium and deterministic stdio peers for both backend profiles.
It requires no model credentials. It checks ordering, cancellation, pagination,
bounded rendering and detail retrieval. Correctness failures exit nonzero.
Timing budgets are diagnostic. Compare repeated runs on the same machine.
The JSON report includes runtime versions, CPU, sample counts and nearest-rank
percentiles.

| Measurement | Interpretation and target |
| --- | --- |
| Stream latency | Timestamp at fixture emission, independent loopback API receipt, browser DOM mutation and following animation frame. Discard five warmup ticks and measure 30 per profile at 90 ms intervals. Target p95 below 50 ms to the frame proxy. Actual panel presentation and model latency are outside the measurement. |
| Reconnect | Reload during an active turn. Measure navigation to a frame with Stop available. Discard one warmup and measure five reloads per profile. Target p95 below 500 ms. |
| Concurrency | Start 20 fixture agents, half of each profile. Verify all turns overlap before cancelling. This measures startup and isolation under waiting turns. |
| Memory | Sample server RSS via ps, excluding browser and agents. Aim below 100 MiB initially. Later samples show growth after different workloads, without forcing garbage collection. |
| History | Send 5,000 turns through the API and verify 10,000 ordered user and assistant messages. Reload, page back and return to the tail. Measure 120 animation-frame intervals during programmatic scrolling. Aim for roughly 60 frames per second on a 60 Hz browser. |
| Large tool | Send 10 MiB of output, open its preview in Chromium and retrieve the complete detail through bounded API pages. Inspect frame gaps and preview time for stalls. |

The browser bundles markdown-it and highlight.js locally. Remend temporarily
completes partial Markdown while a response streams. Once the turn ends the
renderer uses the exact received text. Morphdom updates changed elements and
preserves unchanged content.
This keeps the same project picker, authentication and terminal controls
without introducing React and a second chat state manager. Raw HTML and
remote Markdown images are disabled. Only HTTP and HTTPS links navigate. The
browser updates changed rows on animation frames and mounts at most 120 rows.
The server batches short text deltas for 8 ms. Shorter batches leave more time
for browser rendering and can increase journal writes during dense streams.
