# YYLO Web

Install tmux and use Node 22.13 or newer with built-in SQLite. One listener
serves all projects. From a source build, replace yylo (also available as yy) with ./dist/bin/yylo.sh
inside juno-code. Run yylo web --help to check your installed version.

| Command | Result |
| --- | --- |
| yylo web enable | Start in the background |
| yylo web status | Check the address and password file |
| yylo web disable | Stop the listener while leaving tmux running |
| yylo web serve | Run in the foreground |

Open http://127.0.0.1:4876. Set YYLO_WEB_PORT consistently for another port.
Use PASSWORD from ~/.yylo/web/.env. Restart after changing it. Sign in again
after a restart or one day. Both modes can affect local files. Keep access private.

## Work across folders

Open the sidebar and choose Add project. Enter a name and an existing absolute
folder path. Save the same folder under a new name to rename it. New here opens
the project and agent picker. Simple sends YYLO prompts. Advanced opens a
persistent shell with your account privileges. Start a new conversation to
change modes. Inspect sessions locally with `tmux -L yylo-web ls` and
`tmux -L yylo-web attach -t SESSION`.

Use the arrow to send. Desktop Enter sends and Shift+Enter inserts a line.
Scroll down to hide the header and up to restore it. The sidebar switches
themes and searches projects, titles and transcripts. A dot marks unread activity.
Open the three-dot menu for dates, last seen, harness, model, reported USD cost,
mark unread and branching. Missing usage stays unknown. Pi costs sum reported
message totals in that session, potentially including inherited context.

## History and recovery

The server stores private transcripts and project names in
~/.yylo/web/sessions.sqlite. It imports previous web JSON files without deleting
them. Sign-in and Refresh import standard Pi history from
PI_CODING_AGENT_DIR/sessions (default ~/.pi/agent/sessions). Other providers'
external histories are not imported. Stop the server before copying the database.

Web output is sampled from bounded tmux scrollback while the server runs.
Output lost between samples or beyond scrollback may be absent. Saved text
remains readable after a restart or window loss. A live reply needs its tmux
window or native provider history. Copy context starts a new chat using the
last 24,000 characters. Fork Pi uses native branching on an imported Pi session.
Select the action, enter a message and send.

## iPhone

The listener binds only to IPv4 loopback. A phone needs a separately configured
private connection to the Mac. Once reachable in Safari, use Share and Add to
Home Screen. No public tunnel or offline access is included.
