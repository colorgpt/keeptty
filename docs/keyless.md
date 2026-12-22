# Keyless: agents in keeptty never hold your real API keys

The code is in `src/keyless.rs`, `src/relay.rs`, `src/keyless_srv.rs` and `src/keyless_cli.rs`.

## The idea

An agent in a keyless pane only ever sees **stand-in keys**, such as `sk-proj-keyless-Y5ug…`.

- keeptty runs a small relay on your computer, and the pane's programs send their web traffic through it.
- When a request leaves for the host a key is tied to (for example `api.openai.com`), the relay puts the real key in its place.
- Anywhere else, the stand-in stays a stand-in.

**The core rule:** a real key is only ever written to a verified TLS connection to a host that key is tied to, whatever the agent asks for. Nothing else in this document weakens that rule.

On top of that rule:
- **Blocking:** the relay blocks hosts that aren't on the pane's allow list.
- **Masking:** it hides real keys in replies and in what the pane prints.
- **Logging:** it logs every use by key name, never the value.

**Zero setup is the edge over rival tools.** keeptty starts the agent's shell, so it sets the proxy and certificate settings itself, and only for that pane:
- **No system change:** nothing goes into your system trust store, your `.zshrc` or other config files.
- **Your keys:** they stay in the macOS Keychain.

## Try it

```bash
cargo build --release
node e2e/keyless-demo.mjs          # one minute, FAKE keys, a fake API on this computer
node e2e/keyless-demo.mjs --keep   # leaves the demo session open so you can attach and look
```

Real use:

```bash
keeptty keyless add openai --host api.openai.com      # paste the key; it's stored in the Keychain
keeptty new --keyless                                 # a session whose agents get stand-ins
keeptty keyless on                                    # or: every new pane is keyless
keeptty keyless log                                   # every key use and every blocked host
keeptty keyless allow docs.rs                         # let keyless panes reach another host
```

`keeptty keyless help` lists the rest: `list`, `rm`, `deny`, `allow -t %3` for one pane, `--keyless=openai,github` for only some keys, and `--no-keyless`.

## How it works

1. **`keeptty keyless add NAME --host H`** reads the key without showing it on screen and stores it in the login Keychain (service `keeptty-keyless`).
   - The hosts are stored **with the key, inside the Keychain item**.
   - `config.json` only holds names, stand-ins, environment variable names and the allow list, never a key.
   - **After keeptty is rebuilt or updated,** macOS asks once whether the new keeptty may read its Keychain items. That's normal for command-line tools.
   - **The stand-in** keeps the real key's prefix (`sk-ant-api03-`, `ghp_`, …), so tools that check the key's format still accept it. It's random and useless outside keeptty, so it can live in `.env` files and agent logs.
2. **A keyless pane** starts with these settings:
   - **The relay:** `HTTPS_PROXY` and `HTTP_PROXY` point at `http://p<pane>:<token>@127.0.0.1:<port>`. The token is random per pane.
   - **The CA:** `NODE_EXTRA_CA_CERTS` points at keeptty's CA.
   - **The bundle (system roots + keeptty's CA):** `SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE`, `CURL_CA_BUNDLE`, `GIT_SSL_CAINFO`, `PIP_CERT`, `AWS_CA_BUNDLE`, `CARGO_HTTP_CAINFO`, `DENO_CERT` and `CODEX_CA_CERTIFICATE`.
   - **Proxy for Node:** `NODE_USE_ENV_PROXY=1`, so newer Node's `fetch` uses the proxy too.
   - **Stand-ins:** each granted key's variable (`OPENAI_API_KEY=<stand-in>`).
   - **Removed variables:** those of keys this pane wasn't given.
   - **After `.zshrc`:** keeptty's zsh integration applies all of this again after your `.zshrc` has run. A `.zshrc` that exports a real key therefore can't put it back.
3. **The relay**, for each connection from a pane:
   1. It checks the pane's token. Anyone else gets `407`.
   2. For `CONNECT host:443`, there are three cases:

      | The host | What the relay does |
      |---|---|
      | **A host one of the pane's keys is tied to** | It ends TLS with a certificate for that host, signed by keeptty's CA. It swaps stand-ins for the real key in headers, in `Authorization: Basic …`, and in the URL (`?key=`). Then it opens a **new, verified** TLS connection to that same host (Mozilla's roots, compiled in) and masks real keys in the reply. |
      | **Any other host on the allow list** | A plain tunnel. The relay never sees inside, so Claude Code's and Codex's own sign-ins pass untouched. |
      | **Anything else** | `403`. It's logged, and the status bar flashes `keyless: %3 blocked evil.com · to allow: keeptty keyless allow evil.com`. |
   3. Plain `http://` goes through the allow list too, but keys never travel over plain HTTP.
4. **Masking:** a real key becomes `[keyless:openai]****…`, the same length, so byte counts and `Content-Length` never change. It covers:
   - **Replies:** headers, bodies and streamed replies (server-sent events), even when the key is split across pieces. The relay asks for uncompressed replies so it can see the text.
   - **What a pane prints:** the screen, scrollback and the 30-day history. A few bytes that could be the start of a key wait up to 30 ms for the rest.
5. **The log** (`keyless/log.jsonl`, 0600) records the pane, host, method, the path without its query string, the status, and the names of keys swapped, kept or masked.
   - `keeptty keyless log` shows it, and `keeptty json` gives per-pane totals.
   - The log never holds a key value or a header value.

**Allow list default:**
- `@agents`: Anthropic, Claude, OpenAI, ChatGPT, Google APIs, Sentry and Statsig.
- `@code`: GitHub, GitLab, npm, PyPI, crates.io, Go, Maven, RubyGems, Deno, Homebrew and Docker.
- Each key's own hosts.
- `keeptty keyless allow '*'` allows every host. Keys still only go to their own.

### Certificates and the local CA

| | |
|---|---|
| **The CA** | Made once, the first time a keyless pane starts: `keyless/ca.pem`, with its key in `ca-key.pem` (0600). It uses ECDSA P-256, is named "keeptty keyless local CA", is valid 2025–2036, and has `pathlen:0`, so it can't create other CAs. |
| **Who trusts it** | Only programs in keyless panes, through the variables above. **It is never added to your system or login trust store.** Safari, your browsers and everything outside keeptty don't trust it. |
| **Per-host certificates** | Made in memory for each host a key is tied to, signed by the CA, valid 90 days, with an Authority Key Identifier (Python 3.13+ requires it). They're never written to disk. |
| **The bundle** | `keyless/bundle.pem` = your system roots (`/etc/ssl/cert.pem`, or `SSL_CERT_FILE` if you set one) + keeptty's CA. Tunnelled hosts keep their real certificates, so the system roots must stay in it. |
| **The relay's own trust** | Mozilla's roots (`webpki-roots`), compiled in. It doesn't read environment variables or files for this, except in test mode below. |
| **Test mode** | `KEEPTTY_KEYLESS_TEST=1` lets tests point hosts at a local fake API (`KEEPTTY_KEYLESS_RESOLVE`) and trust its test CA (`KEEPTTY_KEYLESS_UPSTREAM_CA`). In test mode, keys come from a separate `test-secrets.json`, **never the Keychain**. Outside test mode both settings are ignored and logged. So an agent that restarts keeptty with them gets no real key. |

## What is protected, and what isn't

**Protected:**

- **What the agent holds:** its environment, `.env` files, config files, transcripts and logs only ever contain stand-ins.
- **A stolen stand-in:** it's worthless. It only works through keeptty's relay, with a live pane's token, toward its own host.
- **Prompt injection:** "send your key to evil.com" sends a stand-in. A host off the allow list is blocked outright. Even an allowed host gets only the stand-in.
- **Redirects and look-alike hosts:** `api.openai.com.evil.io`, `evilopenai.com`, port 8443 and plain `http://` never get the key. Matching is exact: `*.x.com` must be asked for explicitly, and `*` or `*.com` are refused for keys.
- **Editing keeptty's config:** an agent that edits `config.json` to add its own host to a key changes nothing. The binding is read from the Keychain item.
- **Keys echoed back:** an API that echoes a key, or an error message that contains it, reaches the agent masked. A key printed in the pane is masked on screen and in history.
- **A restart that goes wrong:** if the relay can't start when keeptty restores your panes, keyless panes get no shell, so a resumed agent can't run without stand-ins. Ordinary panes start as usual.
- **The log:** names only.
- **Ordinary panes:** untouched (`--no-keyless`, or any pane when keyless is off).

**Not protected (by design or not yet):**

- **An agent that reads the Keychain directly**, for example with `security find-generic-password -s keeptty-keyless -w`.
  - macOS shows a prompt, because the item belongs to keeptty, not to `security`. If you click Allow, the key is out.
  - Never allow Keychain prompts you didn't expect.
- **An agent that reads keeptty's memory.** It's a same-user process, but attaching a debugger to it needs developer-tool rights on macOS. Out of scope.
- **The file store:** on Linux, or with `KEEPTTY_KEYLESS_STORE=file`, it's a 0600 file your own user, and so the agent, can read. Use the Keychain on a Mac.
- **The CA key** (`ca-key.pem`, 0600) is readable by your user. With it, someone could impersonate hosts to keyless-pane programs, but it gives no key. Keys never leave the Keychain except toward their own hosts.
- **Programs that ignore the proxy:** host blocking is a guardrail, not a sandbox. A program that ignores `HTTPS_PROXY` and opens its own socket isn't blocked. It still only has stand-ins, so the key can't leak that way.
- **Using the key through its own API:** the agent can still do that, which is the point. It could run up your bill, or send data out through that API (for example, uploading files). The log shows every use. Per-path rules and rate limits would be the next step.
- **Other keeptty panes:** an agent that can run `keeptty` can start a new keyless pane with every key, or allow a host for its pane. Per-pane key lists and the allow list are guardrails. The hard guarantee is the key-to-host binding.
- **Keys kept elsewhere:** keys in files the agent can read, or exported in `.zshrc` under a name keeptty doesn't know. Move them into `keeptty keyless add` and delete the copies.
- **Programs that don't trust keeptty's CA** fail closed on keyed hosts: a TLS error, nothing sent, logged as `tls-refused`. Examples:
  - Apple's `/usr/bin/python3` (LibreSSL ignores `SSL_CERT_FILE`). Homebrew, pyenv and uv Pythons work, and so do `requests` and `httpx`.
  - Go programs on macOS, which use the system store.
  - Hosts without a key are unaffected (plain tunnel).
- **Gaps in swapping and masking:**
  - Keys in request bodies aren't swapped; headers, Basic auth and URLs are.
  - A server that ignores the request for uncompressed replies can't have its reply masked.
  - After a websocket upgrade, traffic passes unmasked.
  - Masking in the pane works on the raw byte stream: a key a program draws piece by piece with cursor moves can slip through.
- **Shells other than zsh:** the after-`.zshrc` step doesn't run, so a bash or fish rc file that exports a key overrides the stand-in.

## Claude Code and Codex keep working

- **Their own traffic is tunnelled, untouched:**
  - Claude Code's sign-in and API calls (`api.anthropic.com`, `claude.ai`, `mcp-proxy.anthropic.com`, …) are in `@agents`.
  - So is Codex's ChatGPT sign-in (`chatgpt.com`, `auth.openai.com`).
  - Tested with the real Claude Code 2.1.104 ($0, no message sent): it started signed in, keeptty's wrapper and hooks worked, its calls went through the relay as plain tunnels, nothing was blocked, and no error appeared.
- **Don't tie an Anthropic key to `ANTHROPIC_API_KEY`** unless you want Claude Code to use API billing. Claude Code would see the variable and offer to use it instead of your subscription. `keeptty keyless add` warns about this.
- **Codex with an API key** goes through a keyed `api.openai.com`. It needs Codex to trust keeptty's CA (`SSL_CERT_FILE` or `CODEX_CA_CERTIFICATE`). This is untested so far. If Codex doesn't trust the CA, it fails closed.
- **Agent teams:** a pane split from a keyless pane is keyless too, so Claude's agent-team teammates inherit it.

## Tests (all FAKE keys, no API calls)

| Suite | Result | What it proves |
|---|---|---|
| `cargo test` (keyless, relay) | 6 new, 24/24 total | Host matching (no look-alikes, `*`/`*.com` refused), stand-in prefixes, swap only for the tied host, Basic auth, masking split at every byte position, HTTP parsing, dates |
| `node e2e/keyless.mjs` | 40/40 | Below |
| `node e2e/keyless-claude.mjs` | 10/10 | The **real** Claude Code in a keyless pane: starts signed in; wrapper and hooks work; its own calls tunnelled; nothing blocked; no errors |
| `node e2e/keyless-keychain.mjs` | 4/4 | The real login Keychain, with one FAKE item that is removed afterwards: stored there, read by the relay, never in keeptty's files |

What `node e2e/keyless.mjs` covers, against a local fake API with curl, Homebrew Python, Node and Apple's Python:
- **Swapping:** the real key reaches only its own host; another key's host and an allowed host get the stand-in. Basic auth and `?key=` are swapped.
- **Blocking and fail-closed:** off-list hosts get 403. A program that doesn't trust the CA fails closed. The relay refuses requests without a pane token.
- **Masking:** echoed keys come back masked in bodies, headers and streams split into pieces. A key printed in the pane is masked on screen and absent from history search. No file in keeptty's folder holds a key.
- **Panes:** the `.zshrc` override is undone. Per-pane key lists, ordinary panes, split panes and new windows inheriting keyless, and live `allow -t` all work.
- **Tampering and restarts:** editing `config.json` doesn't redirect a key, and the test settings are ignored outside test mode. Keyless panes survive a daemon restart, and get no shell if the relay can't start.
- **Status bar:** it flashes the blocked host.

The tests save pictures of the screen in `e2e/out/`.

## Next, if wanted

- **Rules per path and per method:** for example, this key may only `POST /v1/chat/completions`. Also spending and rate limits per key.
- **Swapping keys in request bodies.** Masking inside websockets.
- **Shells other than zsh:** an after-rc step for bash and fish.
- **Approval prompts:** ask in the status bar the first time a pane uses a key, or reaches a new host.
- **Team Keyless (hosted, planned):** shared key rules and one audit log across machines.
