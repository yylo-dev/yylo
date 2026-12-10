export const page = String.raw`<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8" />
    <title>YYLO</title>
    <meta name="viewport" content="width=device-width,initial-scale=1,viewport-fit=cover" />
    <meta name="apple-mobile-web-app-capable" content="yes" />
    <link rel="manifest" href="/manifest.webmanifest" />
    <style>
      :root {
        color-scheme: light;
        --bg: #fff;
        --rail: #f5f6f4;
        --ink: #202723;
        --muted: #606963;
        --line: #dde1dc;
        --soft: #e5efe9;
        --accent: #17634d;
        --on: #fff;
      }
      :root.dark {
        color-scheme: dark;
        --bg: #181c1a;
        --rail: #101412;
        --ink: #edf1ee;
        --muted: #adb9b1;
        --line: #353d38;
        --soft: #253d32;
        --accent: #93d9b7;
        --on: #10291e;
      }
      * {
        box-sizing: border-box;
      }
      body {
        margin: 0;
        background: var(--bg);
        color: var(--ink);
        font: 15px/1.5 system-ui;
      }
      [hidden] {
        display: none !important;
      }
      button,
      input,
      select,
      textarea {
        font: inherit;
        color: inherit;
        background: transparent;
        border: 0;
        border-radius: 10px;
        padding: 9px;
        min-width: 0;
      }
      button {
        cursor: pointer;
        min-height: 40px;
      }
      button:hover,
      button.active {
        background: var(--soft);
      }
      button:disabled {
        opacity: 0.45;
        cursor: default;
      }
      input,
      select {
        border: 1px solid var(--line);
        background: var(--bg);
        width: 100%;
        font-size: 16px;
      }
      label {
        display: block;
        margin: 14px 0;
      }
      small,
      .muted {
        color: var(--muted);
        font-size: 13px;
      }
      .row,
      header,
      footer {
        display: flex;
        align-items: center;
        gap: 6px;
      }
      .grow {
        flex: 1;
        min-width: 0;
      }
      .clip {
        white-space: nowrap;
        overflow: hidden;
        text-overflow: ellipsis;
      }
      .primary {
        background: var(--accent);
        color: var(--on);
        padding-inline: 16px;
      }
      .primary:hover {
        background: var(--accent);
        filter: brightness(0.93);
      }
      #login,
      dialog {
        width: min(92vw, 390px);
        padding: 24px;
        background: var(--bg);
        color: inherit;
        border: 1px solid var(--line);
        border-radius: 18px;
      }
      #login {
        margin: 15vh auto;
      }
      dialog::backdrop,
      #shade {
        background: #0006;
      }
      #app {
        display: flex;
        height: 100dvh;
        overflow: hidden;
      }
      aside {
        width: 285px;
        display: flex;
        flex-direction: column;
        gap: 10px;
        background: var(--rail);
        border-right: 1px solid var(--line);
        padding: 12px 12px max(12px, env(safe-area-inset-bottom));
      }
      .brand {
        letter-spacing: 0.12em;
        font-weight: 750;
      }
      nav {
        overflow: auto;
        flex: 1;
      }
      summary {
        cursor: pointer;
        font-weight: 600;
        padding: 10px 4px;
        overflow-wrap: anywhere;
      }
      nav button {
        text-align: left;
        width: 100%;
        padding: 7px 12px;
      }
      .project-row { position:relative; }
      .project-row summary { padding-right:44px; min-height:42px; }
      nav .quick { position:absolute; top:0; right:0; width:40px; height:40px; text-align:center; padding:0; font-size:20px; color:var(--accent); }
      nav small {
        display: block;
      }
      details {
        margin-bottom: 6px;
      }
      .dot {
        color: var(--accent);
        font-size: 12px;
      }
      main {
        flex: 1;
        min-width: 0;
        display: flex;
        flex-direction: column;
      }
      header {
        height: 48px;
        flex: none;
        padding: 0 12px;
        border-bottom: 1px solid var(--line);
        transition: margin 0.16s;
      }
      header.away {
        margin-top: -48px;
      }
      header:has(:focus-visible) {
        margin-top: 0;
      }
      #feed {
        overflow: auto;
        flex: 1;
        overflow-anchor: none;
        padding: 20px 16px;
        scrollbar-gutter: stable;
      }
      #messages,
      #compose {
        max-width: 760px;
        margin: auto;
        width: 100%;
      }
      section {
        margin: 0 0 24px;
        overflow-wrap: anywhere;
        white-space: pre-wrap;
        font-size: 16px;
        line-height: 1.65;
      }
      section.user {
        margin-left: auto;
        width: fit-content;
        max-width: 88%;
        padding: 10px 16px;
        background: var(--soft);
        border-radius: 18px 18px 4px 18px;
      }
      section.terminal,
      section.history {
        font:
          14px/1.55 ui-monospace,
          monospace;
      }
      section small {
        display: block;
        font-weight: 600;
        margin-bottom: 5px;
      }
      #empty {
        text-align: center;
        margin: 18vh auto 0;
      }
      h1 {
        font-size: clamp(24px, 4vw, 34px);
        letter-spacing: -0.04em;
        margin: 4px;
      }
      h2 {
        margin: 0;
      }
      #dock {
        padding: 0 14px max(14px, env(safe-area-inset-bottom));
      }
      #compose {
        border: 1px solid var(--line);
        border-radius: 20px;
        padding: 7px;
        box-shadow: 0 4px 20px #00000009;
      }
      #compose:focus-within {
        border-color: var(--accent);
      }
      textarea {
        width: 100%;
        resize: none;
        display: block;
        font-size: 16px;
        max-height: 25vh;
      }
      #send {
        width: 42px;
        height: 42px;
        border-radius: 50%;
        display: grid;
        place-items: center;
        padding: 0;
      }
      #notice {
        color: var(--accent);
        max-width: 760px;
        margin: 0 auto;
        overflow-wrap: anywhere;
      }
      #meta {
        white-space: pre-line;
        overflow-wrap: anywhere;
      }
      #shade {
        position: fixed;
        inset: 0;
        z-index: 1;
      }
      :focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
      #older, #newer, #latest { display: block; margin: 0 auto 10px; color: var(--accent); }
      #permissions { max-width: 760px; margin: 0 auto 6px; }
      #permissions:empty { display: none; }
      #permissions { overflow: auto; max-height: 38vh; overflow-wrap: anywhere; }
      #modelLabel { margin: 0; min-width: 0; max-width: 44%; }
      #nativeModel, #target, #prepare {
        min-height: 36px;
        padding: 6px 10px;
        background: var(--rail);
        border: 1px solid var(--line);
        border-radius: 20px;
        font-size: 13px;
        font-weight: 550;
      }
      #nativeModel { width: 100%; text-overflow: ellipsis; cursor: pointer; }
      #nativeModel:disabled { cursor: default; color: var(--muted); opacity: 1; }
      #target { max-width: 36%; }
      #prepare {
        display: inline-flex;
        flex: none;
        align-items: center;
        gap: 6px;
        width: max-content;
        min-height: 32px;
        padding: 5px 10px;
        color: var(--accent);
        background: var(--soft);
        border-color: transparent;
      }
      #prepare:hover, #prepare:focus-visible { border-color: var(--accent); }
      #target:hover { background: var(--soft); }
      #compose { padding: 9px 11px; box-shadow: 0 3px 15px #0000000a; }
      #compose:focus-within { box-shadow: 0 0 0 1px var(--accent), 0 4px 18px #0000000a; }
      #prompt { outline: none; padding: 5px 6px 11px; line-height: 1.5; }
      #compose footer { gap: 7px; }
      #mic { flex:none; padding:7px; color:var(--accent); }
      #mic svg { display:block; }
      #mic .square, #mic.recording .microphone { display:none; }
      #mic.recording .square { display:block; }
      #mic.recording { color:#fff; background:#ae293c; }
      #recording { padding:6px; }
      #recordStatus { overflow-wrap:anywhere; }
      #preview, .native.voice audio { display:block; width:100%; max-width:360px; height:40px; }
      .native.voice { margin-left:auto; max-width:360px; }
      #compose:has(#mic:not([hidden])) footer { flex-wrap:wrap; }
      #composerHint { display: flex; gap: 10px; justify-content: space-between; max-width: 760px; margin: 7px auto 0; }
      #composerHint small { font-size: 12px; }
      #shortcut { text-align: right; }
      #feed { padding-top: 28px; padding-bottom: 24px; }
      #empty { max-width: 550px; margin-top: min(16vh, 150px); }
      #connection { text-align: center; margin: min(18vh, 160px) auto 0; }
      #choose { color: var(--accent); background: var(--soft); padding: 10px 16px; margin: 12px 0; }
      #nativeHint { max-width: 360px; margin: 8px auto; }
      #bar { padding-inline: 16px; }
      #title { font-weight: 600; }
      .brand { color: var(--accent); }
      .native.assistant { margin: 18px 0 20px; }
      .speaker { text-transform: capitalize; color: var(--accent); margin-bottom: 8px; }
      .markdown { line-height: 1.64; }
      .markdown :is(h1,h2,h3,h4) { line-height: 1.25; letter-spacing: -.025em; margin: 1.2em 0 .48em; }
      .markdown h1 { font-size: 1.55em; }
      .markdown h2 { font-size: 1.3em; }
      .markdown h3 { font-size: 1.12em; }
      .markdown :is(p,ul,ol,blockquote) { margin-block: .72em; }
      .markdown :is(ul,ol) { padding-left: 1.5em; }
      .markdown li + li { margin-top: .28em; }
      .markdown li::marker { color: var(--muted); }
      .markdown .file-ref {
        display: inline; min-height: 0; line-height: inherit; padding: 2px 6px;
        color: var(--accent); background: var(--soft); border-radius: 5px;
        font: 0.92em/1.4 ui-monospace, monospace; overflow-wrap: anywhere;
      }
      .file-ref:hover { text-decoration: underline; }
      #filePath { overflow-wrap: anywhere; }
      .code-bar { display: flex; align-items: center; justify-content: space-between; padding: 2px 12px;
        border: 1px solid var(--line); border-radius: 12px 12px 0 0; background: var(--rail);
        font: 12px/1.4 system-ui; color: var(--muted); }
      .code-bar button { min-height: 30px; padding: 4px 6px; }
      .code-bar + pre { margin-top: 0; border: 1px solid var(--line); border-top: 0; border-radius: 0 0 12px 12px; padding: 14px; }
      .native.usage summary { font-weight: 500; }
      .native.tool summary, .native.permission, .native.resolved {
        overflow: hidden; white-space: nowrap; text-overflow: ellipsis;
      }
      .native.tool { padding: 7px 12px; margin-bottom: 8px; }
      .native.user { margin-block: 20px; }
      .approval p { max-height: 12vh; overflow: auto; white-space: pre-wrap; }
      .approval details { max-height: 16vh; overflow: auto; }
      .approval summary { padding: 3px 0; }
      .approval button { min-height: 36px; }
      .approval { font-size: 14px; }
      .approval p { margin: 5px 0; }
      .approval, .native.tool { border: 1px solid var(--line); border-radius: 12px; padding: 10px 14px; }
      .approval { border-color: var(--accent); }
      .approval button { background: var(--soft); margin: 4px; }
      .native { margin-bottom: 14px; }
      .native.tool { font-size: 14px; }
      .native details { margin: 0; }
      .native summary { padding: 3px; }
      .native.status, .native.usage, .native.resolved, .native.permission { font-size: 13px; color: var(--muted); }
      .native.error { border-left: 3px solid #cb6548; padding-left: 12px; }
      .markdown { white-space: normal; }
      .markdown > :first-child { margin-top: 0; }
      .markdown > :last-child { margin-bottom: 0; }
      .markdown a { color: var(--accent); }
      .markdown table { display: block; overflow-x: auto; border-collapse: collapse; }
      .markdown th, .markdown td { padding: 5px 10px; border: 1px solid var(--line); }
      .markdown blockquote { margin-left: 0; padding-left: 12px; border-left: 3px solid var(--line); }
      code, pre { font: 14px/1.55 ui-monospace, monospace; }
      code { background: var(--rail); padding: 2px 4px; border-radius: 4px; }
      pre { white-space: pre-wrap; overflow: auto; max-height: 42vh; background: var(--rail); padding: 12px; border-radius: 8px; }
      pre code { padding: 0; }
      .markdown pre { white-space: pre; }
      .removed { border-left: 4px solid #cb6548; }
      .added { border-left: 4px solid var(--accent); }
      .hljs-keyword, .hljs-literal, .hljs-number { color: #8244ac; }
      .dark .hljs-keyword, .dark .hljs-literal, .dark .hljs-number { color: #d4a1ff; }
      .hljs-string, .hljs-title, .hljs-attr { color: var(--accent); }
      .hljs-comment { color: var(--muted); font-style: italic; }
      @media (max-width: 720px) {
        aside {
          position: fixed;
          inset: 0 auto 0 0;
          z-index: 2;
          width: min(88vw, 330px);
        }
        header {
          padding: 0 5px;
        }
        #dock { padding: 0 12px max(8px, env(safe-area-inset-bottom)); }
        #feed { padding: 18px 18px 12px; scrollbar-gutter: auto; }
        #bar { padding-inline: 6px; }
        #compose { padding: 7px 9px; }
        #compose footer { gap: 5px; }
        #nativeModel, #target { min-height: 38px; padding-inline: 8px; }
        #prepare { min-height: 36px; }
        #send { width: 38px; height: 38px; min-height: 38px; flex: none; }
        #composerHint { margin-top: 5px; }
        #composerHint small { font-size: 11px; }
        #empty { margin-top: 6vh; }
        .markdown { line-height: 1.55; }
        button {
          min-height: 44px;
        }
      }
      @media (max-width: 390px), (max-height: 470px) {
        #shortcut { display: none; }
        #modelLabel { max-width: 34%; }
        #prepare { font-size: 12px; }
      }
      @media (max-height: 470px) {
        #permissions { max-height: 32vh; }
        #empty { margin-top: 0; }
      }
    </style>
  </head>
  <body>
    <form id="login">
      <span class="brand">YYLO</span>
      <h2>Local workspace</h2>
      <label for="password">Password</label>
      <div class="row">
        <input id="password" type="password" autocomplete="current-password" autocapitalize="none" spellcheck="false" aria-describedby="passwordHint" required data-token-paste />
        <button type="button" id="reveal" aria-controls="password" aria-label="Show password">Show</button>
      </div>
      <p class="muted" id="passwordHint">Run <code>yy web status</code> to find the password file. Paste the password value. For generated passwords, you can also paste the whole <code>PASSWORD=</code> line into the empty field.</p>
      <p id="authError" role="alert"></p>
      <button id="signIn" class="primary">Sign in</button>
    </form>
    <div id="app" hidden>
      <div id="shade" hidden></div>
      <aside id="side">
        <div class="row">
          <span class="brand grow">YYLO</span
          ><button id="close" aria-label="Close sidebar">×</button>
        </div>
        <button class="primary" id="newChat">＋ New conversation</button>
        <input
          id="search"
          type="search"
          placeholder="Search conversations"
          aria-label="Search conversations"
        />
        <div class="row">
          <small class="grow">PROJECTS</small><button id="add">＋ Add project</button>
        </div>
        <nav id="items"></nav>
        <footer>
          <button id="theme">Theme</button><button id="sync">Refresh</button
          ><button id="logout">Sign out</button>
        </footer>
      </aside>
      <main>
        <header id="bar">
          <button id="browse" aria-label="Toggle projects">☰</button
          ><b class="grow clip" id="title">New conversation</b
          ><button id="newTop" aria-label="New conversation">＋</button
          ><button id="info" aria-label="Session details">•••</button>
        </header>
        <div id="feed" tabindex="0">
          <div id="empty">
            <small id="context"></small>
            <h1>What are we working on?</h1>
            <button id="choose">Choose project and agent</button>
            <p id="nativeHint" class="muted">Native agents can run tools without asking. Use a trusted project.</p>
          </div>
          <div id="connection" hidden></div>
          <button id="older" hidden>Earlier activity</button>
          <div id="messages" aria-label="Conversation"></div>
          <button id="newer" hidden>Later activity</button>
        </div>
        <div id="dock">
          <button id="latest" hidden>Jump to latest</button>
          <div id="permissions" aria-live="polite"></div>

          <div id="notice" role="status"></div>
          <form id="compose">
            <div id="recording" hidden>
              <div class="row"><small id="recordStatus" class="grow"></small>
                <button type="button" id="discard" aria-label="Discard recording">Discard</button></div>
              <audio id="preview" aria-label="Voice message preview" controls hidden></audio>
            </div>
            <textarea
              rows="1"
              id="prompt"
              aria-label="Message or command"
              placeholder="Message your agent…"
              required
            ></textarea>
            <footer>
              <button type="button" class="clip" id="target"></button
              ><button type="button" id="prepare" aria-describedby="prepareHint"
                title="Connect to the selected agent to see available models. Your draft stays unsent.">
                <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor"
                  stroke-width="1.8" stroke-linecap="round" aria-hidden="true">
                  <path d="M3 7h4m6 0h8M3 17h8m6 0h4" />
                  <circle cx="10" cy="7" r="3" /><circle cx="14" cy="17" r="3" />
                </svg>Models</button
              ><label id="modelLabel" hidden><select id="nativeModel" aria-label="Model for next message"></select></label
              ><span class="grow"></span
              ><button type="button" id="mic" hidden aria-label="Record voice message">
                <svg width="21" height="21" viewBox="0 0 24 24" aria-hidden="true">
                  <g class="microphone" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round">
                    <rect x="9" y="2" width="6" height="13" rx="3"/><path d="M5 11a7 7 0 0 0 14 0M12 18v4m-4 0h8"/>
                  </g><rect class="square" x="5" y="5" width="14" height="14" rx="2" fill="currentColor"/>
                </svg></button
              ><button type="button" id="stop" hidden>Stop</button
              ><button id="send" class="primary" aria-label="Send" title="Send">
                <svg
                  width="21"
                  height="21"
                  viewBox="0 0 24 24"
                  fill="none"
                  stroke="currentColor"
                  stroke-width="2"
                  stroke-linecap="round"
                  stroke-linejoin="round"
                  aria-hidden="true"
                >
                  <path d="M12 20V4M5 11l7-7 7 7" />
                </svg>
              </button>
            </footer>
          </form>
          <span id="prepareHint" hidden>Connect to the selected agent in this project to see available models without sending a message.</span>
          <div id="composerHint"><small id="status" role="status"></small><small id="shortcut"></small></div>
        </div>
      </main>
    </div>
    <dialog id="fileDialog">
      <h2>File path</h2><pre id="filePath"></pre>
      <button data-close>Close</button><button class="primary" id="copyPath">Copy path</button>
    </dialog>
    <dialog id="project">
      <form id="projectForm">
        <h2>Save project</h2>
        <label>Name<input id="name" required maxlength="100" /></label
        ><label
          >Existing folder on this Mac<input
            id="folder"
            required
            placeholder="/path/to/project" /></label
        ><small>Saving the same folder updates its name.</small>
        <p id="projectError"></p>
        <button type="button" data-close>Cancel</button><button class="primary">Save</button>
      </form>
    </dialog>
    <dialog id="setup">
      <h2>New conversation</h2>
      <label>Project<select id="projects"></select></label
      ><button id="another">＋ Add project</button
      ><label
        >Mode<select id="mode">
          <option value="acp">Native · ACP</option>
          <option value="simple">Simple · YYLO</option>
          <option value="advanced">Advanced · Full shell</option>
        </select></label
      ><label id="agentLabel"
        >Agent<select id="agent">
          <option>pi</option>
          <option>claude</option>
          <option>codex</option>
          <option>gemini</option>
          <option>cursor</option>
        </select></label
      >
      <div id="nativeSetup">
        <label>Agent<select id="nativeAgent">
          <option value="pi">Pi</option><option value="antigravity">Antigravity</option>
        </select></label>
        <small id="requirements"></small>
        <p>Only use trusted projects. Agents can run tools and change files without asking. Approval prompts depend on the backend.</p>
      </div>
      <p id="warning" hidden>Full shell access as your local account.</p>
      <button data-close>Cancel</button><button class="primary" id="start">Continue</button>
    </dialog>
    <dialog id="details">
      <h2>Session details</h2>
      <p id="meta"></p>
      <button id="rename">Edit project</button><button id="unread">Mark unread</button
      ><button id="disconnect" hidden>Close idle agent</button><button id="fork">Copy context</button><button data-close>Done</button>
    </dialog>
    <script src="/native.js"></script>
    <script>
      const $ = (id) => document.getElementById(id),
        mobile = matchMedia('(max-width:720px)'),
        feed = $('feed'),
        input = $('prompt');
      let current = null,
        folder = '',
        projects = [],
        items = [],
        agent = 'pi',
        native = true,
        disconnect = null,
        nativeStatus = '',
        offline = false,
        sleeping = false,
        preparing = false,
        connecting = false,
        fork = false,
        busy = false,
        sending = false,
        revision = 0,
        previous = '',
        lastScroll = 0,
        query = 0;
      const collapsed = new Set(),
        drafts = new Map();
      const date = (n) => (n ? new Date(n).toLocaleString() : 'Never');
      function theme(dark) {
        document.documentElement.classList.toggle('dark', dark);
        $('theme').textContent = dark ? '☀ Light' : '☾ Dark';
      }
      theme(
        localStorage.theme
          ? localStorage.theme === 'dark'
          : matchMedia('(prefers-color-scheme: dark)').matches,
      );
      $('theme').onclick = () => {
        const dark = !document.documentElement.classList.contains('dark');
        localStorage.theme = dark ? 'dark' : 'light';
        theme(dark);
      };
      function side(open) {
        $('side').hidden = !open;
        $('shade').hidden = !open || !mobile.matches;
      }
      mobile.onchange = () => side(!mobile.matches);
      side(!mobile.matches);
      $('browse').onclick = () => {
        side($('side').hidden);
        if (!$('side').hidden) list().catch(error);
      };
      $('close').onclick = $('shade').onclick = () => side(false);
      document
        .querySelectorAll('[data-close]')
        .forEach((b) => (b.onclick = () => b.closest('dialog').close()));
      const shortcut = /Mac|iPhone|iPad/.test(navigator.platform) ? '⌘' : 'Ctrl+';
      $('shortcut').textContent = shortcut + 'Enter to send · Shift+Enter for a new line';
      $('send').title = 'Send (' + shortcut + 'Enter)';
      input.setAttribute('aria-keyshortcuts','Meta+Enter Control+Enter');
      async function copyText(button, text) {
        const original = button.textContent;
        try {
          await navigator.clipboard.writeText(text);
          button.textContent = 'Copied';
          setTimeout(() => {button.textContent = original;}, 1200);
        } catch {
          button.textContent = 'Select text to copy';
        }
      }
      $('copyPath').onclick = () => copyText($('copyPath'), $('filePath').textContent);
      $('messages').onclick = (event) => {
        const file = event.target.closest('.file-ref');
        if (file) {
          $('filePath').textContent = file.dataset.path;
          $('fileDialog').showModal();
        }
        const copy = event.target.closest('.copy-code');
        if (copy) copyText(copy, copy.parentElement.nextElementSibling.textContent);
      };
      function error(e) {
        $($('app').hidden ? 'authError' : 'notice').textContent = e.message;
      }
      const voice=YYNative.recorder(labels,message=>{$('notice').textContent=message;});
      async function api(op, data = {}, signal, clip) {
        let body=JSON.stringify({op,...data});
        if(clip){
          const form=new FormData();
          form.append('message',body);
          form.append('seconds',String(clip.seconds));
          form.append('audio',clip.blob,'voice');
          body=form;
        }
        const r = await fetch(clip?'/voice':'/api', {
          signal,
          method: 'POST',
          headers: clip?{}:{ 'Content-Type': 'application/json' },
          body,
        }).catch((e) => {
          if (signal?.aborted) throw e;
          throw Error('Cannot reach YYLO. Check yy web status and reopen the address it reports.');
        });
        const j = await r.json().catch(() => null);
        if (op === 'login' && r.status === 401 && j?.error === 'invalid_password')
          throw Error('Incorrect password. Check the password file for this server with yy web status.');
        if (r.status === 403 && j?.error === 'sign_in_required') {
          voice.clear();
          disconnect?.();
          disconnect = null;
          document.querySelectorAll('dialog[open]').forEach((d) => d.close());
          $('app').hidden = true;
          $('login').hidden = false;
          throw Error('Sign in to continue');
        }
        if (r.status === 403 || r.status === 401)
          throw Error('Access denied. Open the exact address shown by yy web status and try again.');
        if (!j || typeof j !== 'object' || r.status >= 500)
          throw Error('Unexpected server response. Check yy web status and reload this page.');
        if (!r.ok) throw Error(j.error || 'Request failed. Reload and try again.');
        return j;
      }
      function node(tag, text, cls) {
        const n = document.createElement(tag);
        n.textContent = text;
        if (cls) n.className = cls;
        return n;
      }
      function projectName(f) {
        return projects.find((p) => p.folder === f)?.name || f;
      }
      function render() {
        const nav = $('items'),
          scroll = nav.scrollTop;
        nav.replaceChildren();
        for (const p of projects) {
          const rows = items.filter((x) => x.folder === p.folder);
          if ($('search').value && !rows.length) continue;
          const d = node('details', ''),
            s = node('summary', p.name + '  ·  ' + rows.length);
          s.title = p.folder;
          d.append(s);
          d.open = !collapsed.has(p.folder) || !!$('search').value;
          d.ontoggle = () => {
            if (d.isConnected && !$('search').value)
              d.open ? collapsed.delete(p.folder) : collapsed.add(p.folder);
          };
          const pref = defaults(p.folder);
          const add = node('button', '＋', 'quick');
          add.title = 'New chat in ' + p.name + ' · ' + pref.agent + (pref.transport === 'acp' ? ' · ACP' : '');
          add.setAttribute('aria-label',add.title);
          add.onclick = () => { select(null,pref); input.focus(); };
          s.onclick = () => {
            if (!d.open) { collapsed.delete(p.folder); remember(pref); }
          };
          for (const x of rows) {
            const b = node('button', '', x.id === current?.id ? 'active' : '');
            const date=new Date(x.updated), time=node('time',YYNative.relativeTime(x.updated));
            time.dateTime=date.toISOString();
            time.title=date.toLocaleString();
            time.setAttribute('aria-label',time.textContent+', '+time.title);
            const meta=node('small',x.agent+(x.transport==='acp'?' · ACP':'')+' · ');
            meta.append(time);
            b.append(
              node('div', (x.unread ? '●  ' : '') + x.title, 'clip'),
              meta,
            );
            b.title = x.title;
            b.onclick = () => select(x);
            d.append(b);
          }
          const row=node('div','','project-row');
          row.append(d,add);
          nav.append(row);
        }
        nav.scrollTop = scroll;
      }
      async function list(scan = false) {
        await choosing;
        const seq = ++query,
          j = await api('list', { q: $('search').value, scan: scan ? 'yes' : 'no' });
        if (seq !== query) return;
        projects = j.projects;
        items = j.items;
        folder ||= projects[0]?.folder || j.folder;
        if (!projects.some(p=>p.folder===j.folder))
          projects.push({folder:j.folder,name:j.folder.split('/').pop()||j.folder});
        if (!projects.some((p) => p.folder === folder))
          projects.push({ folder, name: folder.split('/').pop() || folder });
        current = items.find((x) => x.id === current?.id) || current;
        render();
        labels();
      }
      function labels() {
        $('title').textContent = current?.title || projectName(folder);
        $('context').textContent = projectName(folder);
        $('nativeHint').hidden = !native;
        const name = agent === 'pi' ? 'Pi' : agent === 'antigravity' ? 'Antigravity' : agent;
        $('target').textContent = (native ? name : agent === 'shell' ? 'Shell' : agent + ' · Simple') + '  ⌄';
        $('target').title = current ? 'Session details' : 'Choose project and agent';
        $('prompt').placeholder = fork
          ? 'Message for the new branch…'
          : agent === 'shell'
            ? 'Enter a shell command…'
            : 'Message your agent…';
        $('status').textContent = fork
          ? 'Fork on send'
          : sending
            ? 'Sending…'
            : connecting ? 'Connecting…' : native ? nativeStatus || (current ? 'Loading…' : 'Agent default')
            : busy && agent !== 'shell'
              ? 'Working…'
              : agent==='shell' ? 'Full shell access' : '';
        $('status').title = $('status').textContent;
        $('prepare').hidden = voice.active || !native || (!!current && (!offline || sleeping));
        voice.update(native && agent==='antigravity', sending || connecting || (busy && !voice.active));
        input.required=!voice.clip;
        $('prepare').disabled = busy || sending || connecting || voice.active;
        $('stop').textContent = preparing ? 'Cancel' : 'Stop';
        $('stop').hidden = !busy;
        $('disconnect').hidden = !native || !current || busy || offline || !nativeStatus;
        $('send').disabled = voice.capturing || connecting || sending || (native && !!current && !nativeStatus) || (!fork && busy && agent !== 'shell');
      }
      function defaults(f) {
        const p=projects.find(p=>p.folder===f);
        return {folder:f,agent:p?.agent||'pi',transport:p?.transport||'acp'};
      }
      let choosing=Promise.resolve();
      function remember(pref, redraw = true) {
        const {folder,agent,transport}=pref;
        const project=projects.find(p=>p.folder===folder);
        if (!project) return;
        query++;
        projects=[{...project,agent,transport},...projects.filter(p=>p!==project)];
        if (redraw) render();
        $('items').scrollTop=0;
        choosing=choosing.then(()=>api('choose',{folder,agent,transport})).catch(error);
      }
      function setup(f) {
        $('projects').replaceChildren(...projects.map((p) => new Option(p.name, p.folder)));
        $('projects').value = f;
        $('projects').onchange();
        $('setup').showModal();
      }
      $('projects').onchange = () => {
        const {agent,transport}=defaults($('projects').value);
        $('mode').value = transport==='acp' ? 'acp' : agent==='shell' ? 'advanced' : 'simple';
        $('nativeAgent').value = agent === 'antigravity' ? agent : 'pi';
        $('nativeAgent').onchange();
        $('agent').value = agent === 'shell' || agent === 'antigravity' ? 'pi' : agent;
        $('mode').onchange();
      };
      $('nativeAgent').onchange = () => {
        $('requirements').textContent = $('nativeAgent').value === 'pi'
          ? 'Requires pi-acp and a signed-in Pi installation.'
          : 'Requires Antigravity CLI with ACP. Sign in using agy acp --login.';
      };
      $('mode').onchange = () => {
        $('warning').hidden = $('mode').value !== 'advanced';
        $('agentLabel').hidden = $('mode').value !== 'simple';
        $('nativeSetup').hidden = $('mode').value !== 'acp';
      };
      $('newTop').onclick = $('newChat').onclick = $('choose').onclick = () => setup(folder);
      $('start').onclick = () => {
        const folder = $('projects').value;
        const native = $('mode').value === 'acp';
        const agent = native ? $('nativeAgent').value : $('mode').value === 'advanced' ? 'shell' : $('agent').value;
        $('setup').close();
        select(null,{folder,agent,transport:native?'acp':'legacy'});
        input.focus();
      };
      function edit(existing) {
        $('name').value = existing ? projectName(folder) : '';
        $('folder').value = existing ? folder : '';
        $('projectError').textContent = '';
        $('project').showModal();
      }
      $('add').onclick = $('another').onclick = () => edit(false);
      $('rename').onclick = () => edit(true);
      $('projectForm').onsubmit = async (e) => {
        e.preventDefault();
        try {
          const j = await api('project', { name: $('name').value, folder: $('folder').value });
          $('project').close();
          $('setup').close();
          $('details').close();
          await list();
          setup(j.folder);
        } catch (e) {
          $('projectError').textContent = e.message;
        }
      };
      function details() {
        const x = current;
        $('meta').textContent =
          projectName(folder) +
          '\n' +
          folder +
          (x
            ? '\n\nHarness  ' +
              x.agent + (native ? ' · ACP' : '') +
              '\nModel  ' +
              (x.model || 'Unavailable') +
              '\nReported cost  ' +
              (x.cost == null ? 'Unavailable' : '$' + x.cost.toFixed(5)) +
              '\nCreated  ' +
              date(x.created) +
              '\nUpdated  ' +
              date(x.updated) +
              '\nLast seen  ' +
              date(x.last_seen)
            : '');
        $('unread').hidden = !x;
        $('fork').hidden = !x || native || agent === 'shell';
        $('fork').textContent = x?.id.startsWith('pi-') ? 'Fork Pi' : 'Copy context';
        $('details').showModal();
      }
      $('disconnect').onclick = () => {
        $('details').close();
        api('close', {id:current.id}).catch(error);
      };
      $('info').onclick = details;
      $('target').onclick = () => (current ? details() : setup(folder));
      $('fork').onclick = () => {
        fork = !fork;
        $('details').close();
        labels();
        input.focus();
      };
      $('unread').onclick = async () => {
        try {
          await api('unread', { id: current.id });
          $('details').close();
          select(null);
          await list();
        } catch (e) {
          error(e);
        }
      };
      function resize() {
        input.style.height = 'auto';
        input.style.height = input.scrollHeight + 'px';
      }
      input.oninput = resize;
      const draftKey=()=>current?.id||JSON.stringify([folder,agent,native]);
      function select(x,pref=x||defaults(folder),chosen=true) {
        voice.clear();
        drafts.set(draftKey(),input.value);
        folder=pref.folder;
        agent=pref.agent;
        native=pref.transport==='acp';
        if (chosen) remember(pref, false);
        revision++;
        disconnect?.();
        disconnect = null;
        nativeStatus = '';
        if (preparing && current && current.id !== x?.id)
          api('stop',{id:current.id,setupOnly:true}).catch(error);
        preparing = offline = sleeping = false;
        current = x;
        fork = busy = false;
        previous = '';
        $('notice').textContent = '';
        $('messages').replaceChildren();
        $('empty').hidden = !!x;
        if (x) {
          x.unread = 0;
          localStorage.last = x.id;
        } else delete localStorage.last;
        input.value = drafts.get(draftKey()) || '';
        resize();
        $('bar').classList.remove('away');
        if (mobile.matches) side(false);
        labels();
        render();
        if (native && x) {
          disconnect = YYNative.connect(x.id, agent, api, (working, status, closed, opening, asleep) => {
            sleeping = asleep;
            preparing = opening;
            busy = working;
            nativeStatus = status;
            offline = closed;
            labels();
          });
        } else read().catch(error);
      }
      async function read() {
        if (native || !current || document.hidden || $('app').hidden) return;
        const v = revision,
          near = feed.scrollHeight - feed.scrollTop - feed.clientHeight < 85;
        const j = await api('read', { id: current.id, version:previous, seen: near || !previous ? 'yes' : 'no' });
        if (v !== revision) return;
        busy = j.busy;
        labels();
        if (j.offline) $('status').textContent = 'Saved history · window closed';
        if (!j.turns) return;
        const follow = !previous || near;
        previous = j.version;
        $('messages').replaceChildren(
          ...j.turns.map((t) => {
            const s = node('section', '', t.role);
            if (t.role !== 'user') s.append(node('small', t.role === 'assistant' ? agent : t.role));
            s.append(document.createTextNode(t.text));
            return s;
          }),
        );
        if (follow) {feed.scrollTop = feed.scrollHeight;lastScroll=feed.scrollTop}
      }
      feed.onscroll = () => {
        if (native) return;
        const y = feed.scrollTop;
        if (y < 20 || y < lastScroll) $('bar').classList.remove('away');
        else if (y > lastScroll + 2) $('bar').classList.add('away');
        lastScroll = y;
      };
      input.onkeydown = (e) => {
        if (e.key !== 'Enter' || e.altKey || e.isComposing || e.keyCode === 229) return;
        if (e.shiftKey) {
          if (e.metaKey || e.ctrlKey) {
            e.preventDefault();
            input.setRangeText('\n',input.selectionStart,input.selectionEnd,'end');
            resize();
          }
          return;
        }
        if (mobile.matches && !e.metaKey && !e.ctrlKey) return;
        e.preventDefault();
        if (!e.repeat && !$('send').disabled) $('compose').requestSubmit();
      };
      $('prepare').onclick = async () => {
        if (!native || connecting || busy || sending) return;
        const v = revision;
        connecting = true;
        $('notice').textContent = '';
        labels();
        try {
          const j = await api('prepare', {transport:'acp', id:current?.id, folder, agent});
          $('search').value = '';
          await list();
          if (v !== revision) {
            await api('stop',{id:j.id,setupOnly:true});
            return;
          }
          const chat = items.find(x=>x.id===j.id);
          if (!chat) throw Error('Open the new chat from the project list.');
          const draft = input.value, key=draftKey();
          select(chat);
          if (!current || !draft) return;
          drafts.delete(key);
          input.value = draft;
          resize();
          input.focus();
        } catch(e) { error(e); }
        finally { connecting=false; labels(); }
      };
      $('compose').onsubmit = async (e) => {
        e.preventDefault();
        if (sending || $('send').disabled || (!input.value.trim() && !voice.clip)) return;
        const v = revision,
          prompt = input.value;
        sending = true;
        labels();
        $('notice').textContent = '';
        try {
          // A new prompt explicitly returns this tab to the live tail.
          if (native) feed.scrollTop = feed.scrollHeight;
          const j = await api('send', {
            id: current?.id || '',
            folder,
            agent,
            ...(native ? {transport:'acp',model:$('nativeModel').value} : {}),
            mode: agent === 'shell' ? 'advanced' : 'simple',
            prompt,
            fork: fork ? 'yes' : 'no',
          },undefined,voice.clip);
          if(v===revision)voice.clear();
          if (native && current?.id === j.id && v === revision) {
            sessionStorage.removeItem('yy.model.' + j.id);
            list().catch(error);
            if (input.value === prompt) input.value = '';
            resize();
            input.focus();
            if (!$('latest').hidden) $('latest').click();
            return;
          }
          $('search').value = '';
          await list();
          if (v === revision) {
            if (input.value === prompt) input.value = '';
            select(items.find((x) => x.id === j.id));
            input.focus();
          }
        } catch (e) {
          error(e);
        } finally {
          sending = false;
          labels();
        }
      };
      $('stop').onclick = () => api('stop', { id: current.id, setupOnly:preparing }).catch(error);
      let timer;
      $('search').oninput = () => {
        clearTimeout(timer);
        timer = setTimeout(() => list().catch(error), 180);
      };
      $('sync').onclick = () => list(true).catch(error);
      $('logout').onclick = () => {
        voice.clear();labels();
        api('logout')
          .then(() => location.reload())
          .catch(error);
      };
      async function boot() {
        await list(true);
        $('login').hidden = true;
        $('app').hidden = false;
        select(items.find((x) => x.id === localStorage.last) || null,undefined,false);
      }
      const password = $('password'), signIn = $('signIn'), reveal = $('reveal');
      function showPassword(visible) {
        password.type = visible ? 'text' : 'password';
        reveal.textContent = visible ? 'Hide' : 'Show';
        reveal.setAttribute('aria-label', reveal.textContent + ' password');
      }
      reveal.onclick = () => showPassword(password.type === 'password');
      password.oninput = () => { $('authError').textContent = ''; };
      password.onpaste = (e) => {
        if (!password.hasAttribute('data-token-paste') || password.readOnly ||
            password.selectionStart !== 0 || password.selectionEnd !== password.value.length) return;
        const pasted = e.clipboardData?.getData('text/plain');
        const token = pasted?.match(/^\s*(?:PASSWORD=)?([a-fA-F0-9]{64})\s*$/)?.[1];
        if (!token || token === pasted) return;
        e.preventDefault();
        password.setRangeText(token, 0, password.value.length, 'end');
        password.dispatchEvent(new Event('input', { bubbles: true }));
      };
      $('login').onsubmit = async (e) => {
        e.preventDefault();
        if (signIn.disabled) return;
        $('authError').textContent = '';
        signIn.disabled = password.readOnly = true;
        signIn.textContent = 'Signing in…';
        try {
          await api('login', { password: password.value });
          password.value = '';
          showPassword(false);
          await boot();
        } catch (e) {
          error(e);
        } finally {
          signIn.disabled = password.readOnly = false;
          signIn.textContent = 'Sign in';
        }
      };
      boot().catch((e) => {
        if (e.message !== 'Sign in to continue') error(e);
      });
      setInterval(() => read().catch(error), 1600);
      setInterval(() => {
        if (!document.hidden && !$('app').hidden && !$('side').hidden) list().catch(error);
      }, 6000);
    </script>
  </body>
</html>
`;
