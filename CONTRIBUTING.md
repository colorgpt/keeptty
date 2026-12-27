# Contributing to keeptty

Thanks for helping. A few things make pull requests easy to take:

- **Open an issue first** for anything bigger than a small fix, so we can agree on the shape before you write it.
- **Build and test:**

  ```bash
  cargo build --release
  cargo test --release
  cd e2e && npm install && cd ..
  node e2e/e2e.mjs        # plus the suite closest to your change: keys, tmux-keys, history, undo, team, keyless, m6
  ```

  The end-to-end tests run keeptty in a temporary HOME with its own server. They never touch your own sessions, make no API calls, and need `zsh` installed.
- **Never put a real key in a test.** Keyless tests use FAKE keys and a local fake API.
- **Keep the promise in the README:** keeptty sends nothing over the network on its own. No telemetry, ever.
- **One change per pull request**, with a line in the description saying how you tested it.

By sending a pull request you agree to license your work under the same terms as the project (MIT or Apache-2.0, at the user's option).
