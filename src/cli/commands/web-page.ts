export const page = String.raw`<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8" />
    <title>YYLO</title>
    <meta name="viewport" content="width=device-width,initial-scale=1,viewport-fit=cover" />
    <meta name="apple-mobile-web-app-capable" content="yes" />
    <link rel="manifest" href="/manifest.webmanifest" />
    <style>
      * {
        box-sizing: border-box;
      }
      body {
        margin: 0;
        background: #faf9f5;
        color: #222c29;
        font: 16px system-ui;
      }
      [hidden] {
        display: none !important;
      }
      header,
      footer,
      nav,
      .row {
        display: flex;
        align-items: center;
        gap: 10px;
        flex-wrap: wrap;
      }
      header {
        padding: 14px 5%;
        border-bottom: 1px solid #ddd;
        background: white;
      }
      strong {
        font: bold 26px Georgia;
        letter-spacing: 1px;
        margin-right: auto;
      }
      button,
      input,
      select,
      textarea {
        font: inherit;
        color: inherit;
        background: white;
        border: 1px solid #c9cec9;
        border-radius: 8px;
        padding: 11px;
        min-width: 0;
      }
      button {
        cursor: pointer;
      }
      button:hover,
      button[aria-current='true'] {
        background: #e2eee7;
      }
      .primary {
        background: #17493c;
        color: white;
      }
      .primary:hover {
        background: #236452;
      }
      main {
        max-width: 1150px;
        margin: auto;
        display: grid;
        grid-template-columns: 280px minmax(0, 1fr);
        height: calc(100dvh - 80px);
      }
      aside,
      article {
        padding: 20px;
        min-height: 0;
      }
      aside {
        overflow: auto;
        border-right: 1px solid #ddd;
      }
      aside > *,
      nav button,
      textarea {
        width: 100%;
      }
      nav button {
        text-align: left;
        overflow-wrap: anywhere;
      }
      small {
        display: block;
        color: #58655f;
        margin: 6px 0;
        overflow-wrap: anywhere;
      }
      article {
        display: flex;
        flex-direction: column;
        gap: 12px;
      }
      h2 {
        font: 26px Georgia;
        margin: 6px 0;
      }
      pre {
        flex: 1;
        overflow: auto;
        white-space: pre-wrap;
        overflow-wrap: anywhere;
        font: 16px/1.6 system-ui;
        margin: 0;
        padding: 18px;
        background: white;
        border: 1px solid #ddd;
        border-radius: 10px;
      }
      .shell {
        font: 14px/1.5 monospace;
        background: #172720;
        color: white;
      }
      #folder {
        flex: 1;
      }
      #login {
        max-width: 360px;
        margin: 12vh auto;
        padding: 22px;
      }
      #login > * {
        width: 100%;
        margin-bottom: 14px;
      }
      #notice {
        color: #973624;
        padding: 0 5%;
        overflow-wrap: anywhere;
      }
      footer {
        padding-bottom: env(safe-area-inset-bottom);
      }
      #send {
        margin-left: auto;
      }
      @media (max-width: 680px) {
        main {
          display: flex;
          flex-direction: column;
        }
        aside,
        article {
          padding: 12px;
        }
        aside {
          max-height: 40vh;
          border: 0;
        }
        article {
          flex: 1;
        }
        header {
          padding: 9px;
        }
        button {
          min-height: 44px;
        }
      }
    </style>
  </head>
  <body>
    <header>
      <strong>YYLO</strong><button id="browse" hidden>Sessions</button
      ><button id="newChat" hidden>+ New</button><button id="logout" hidden>Sign out</button>
    </header>
    <div role="alert" id="notice"></div>
    <form id="login">
      <h2>Local workspace</h2>
      <label for="password">Password</label
      ><input id="password" type="password" autocomplete="current-password" required /><button
        class="primary"
      >
        Sign in
      </button>
    </form>
    <main hidden id="app">
      <aside id="side">
        <h2>Sessions</h2>
        <input
          type="search"
          id="search"
          placeholder="Search title or folder"
          aria-label="Search sessions"
        />
        <nav id="items"></nav>
      </aside>
      <article>
        <div class="row">
          <select id="mode" aria-label="Mode">
            <option value="simple">Simple · YYLO</option>
            <option value="advanced">Advanced · Full shell</option>
          </select>
          <select id="agent" aria-label="Agent">
            <option>pi</option>
            <option>claude</option>
            <option>codex</option>
            <option>gemini</option>
            <option>cursor</option>
          </select>
        </div>
        <div class="row">
          <input id="folder" aria-label="Working folder" placeholder="Absolute folder path" />
        </div>
        <small id="status"></small>
        <pre id="output" tabindex="0"></pre>
        <textarea id="prompt" rows="3" aria-label="Message or command"></textarea>
        <footer>
          <button id="stop" hidden>Interrupt</button><button id="fork" hidden>Fork</button
          ><button class="primary" id="send">Send</button>
        </footer>
      </article>
    </main>
    <script>
      const el = (id) => document.getElementById(id),
        mobile = () => matchMedia('(max-width:680px)').matches;
      let id = '',
        items = [],
        busy = false,
        version = 0;
      function signed(on) {
        el('app').hidden = !on;
        el('login').hidden = on;
        for (const k of ['browse', 'newChat', 'logout']) el(k).hidden = !on;
      }
      async function api(op, data = {}) {
        const r = await fetch('/api', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ op, ...data }),
        });
        if (r.status === 403) {
          signed(false);
          throw Error(op === 'login' ? 'Incorrect password' : 'Sign in to continue');
        }
        const j = await r.json();
        if (!r.ok) throw Error(j.error);
        return j;
      }
      function error(e) {
        el('notice').textContent = e.message;
      }
      function render() {
        const nav = el('items');
        nav.replaceChildren();
        for (const x of items.filter((x) =>
          (x.title + ' ' + x.folder + ' ' + x.agent)
            .toLowerCase()
            .includes(el('search').value.toLowerCase()),
        )) {
          const b = document.createElement('button'),
            s = document.createElement('small');
          b.textContent = x.title;
          s.textContent = x.agent + ' · ' + x.folder;
          b.append(s);
          b.setAttribute('aria-current', String(x.id === id));
          b.onclick = () => select(x);
          nav.append(b);
        }
        if (!nav.children.length) nav.textContent = 'No sessions found.';
      }
      async function list() {
        const j = await api('list');
        signed(true);
        items = j.items;
        if (!el('folder').value) el('folder').value = j.folder;
        render();
      }
      function select(x) {
        id = x?.id || '';
        version++;
        el('send').disabled = false;
        el('notice').textContent = '';
        el('mode').value = x?.agent === 'shell' ? 'advanced' : 'simple';
        if (x) {
          el('folder').value = x.folder;
          if (x.agent !== 'shell') el('agent').value = x.agent;
        }
        for (const k of ['mode', 'agent', 'folder']) el(k).disabled = !!id;
        el('side').hidden = mobile();
        el('output').textContent = '';
        el('stop').hidden = true;
        render();
        mode();
        read().catch(error);
      }
      function mode() {
        const shell = el('mode').value === 'advanced';
        el('agent').hidden = shell;
        el('output').className = shell ? 'shell' : '';
        el('status').textContent = shell
          ? 'Full shell access as your local account.'
          : 'Simple sends messages through YYLO. Agents can use local tools.';
        el('prompt').placeholder = shell ? 'Enter a shell command' : 'Message your agent…';
        el('fork').hidden = !id || shell;
        el('fork').textContent = id.startsWith('pi-') ? 'Fork Pi' : 'Copy context';
        if (!id)
          el('output').textContent = shell
            ? 'Your first command opens a persistent shell.'
            : 'Choose a folder and an agent, or open a previous session.';
      }
      async function read() {
        if (!id || el('app').hidden) return;
        const v = version,
          j = await api('read', { id });
        if (v !== version) return;
        const out = el('output'),
          bottom = out.scrollTop + out.clientHeight >= out.scrollHeight - 40 || !out.textContent;
        if (out.textContent !== j.history) {
          out.textContent = j.history;
          if (bottom) out.scrollTop = out.scrollHeight;
        }
        el('stop').hidden = !j.busy;
        el('send').disabled = busy || (j.busy && el('mode').value === 'simple');
      }
      async function send(fork) {
        if (busy) return;
        busy = true;
        el('send').disabled = true;
        el('notice').textContent = '';
        try {
          const j = await api('send', {
            id,
            mode: el('mode').value,
            folder: el('folder').value,
            agent: el('agent').value,
            prompt: el('prompt').value,
            fork,
          });
          el('prompt').value = '';
          await list();
          select(items.find((x) => x.id === j.id));
        } finally {
          busy = false;
          el('send').disabled = false;
        }
      }
      el('login').onsubmit = (e) => {
        e.preventDefault();
        api('login', { password: el('password').value })
          .then(() => {
            el('password').value = '';
            return list();
          })
          .then(() => select())
          .catch(error);
      };
      el('logout').onclick = () =>
        api('logout')
          .then(() => location.reload())
          .catch(error);
      el('browse').onclick = () => {
        el('side').hidden = !el('side').hidden;
        if (!el('side').hidden) list().catch(error);
      };
      el('search').oninput = render;
      el('newChat').onclick = () => {
        el('prompt').value = '';
        select();
        el('send').disabled = false;
      };
      el('mode').onchange = mode;
      el('send').onclick = () => send('no').catch(error);
      el('fork').onclick = () => send('yes').catch(error);
      el('stop').onclick = () => api('stop', { id }).catch(error);
      list()
        .then(() => select())
        .catch((e) => {
          if (e.message !== 'Sign in to continue') error(e);
        });
      setInterval(() => {
        if (!document.hidden && !id.startsWith('pi-')) read().catch(error);
      }, 1800);
    </script>
  </body>
</html>
`;
