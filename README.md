# sunbird-pronoundb

a [sunbird](https://sunbird.tools) plugin that shows people's pronouns next to the timestamp in discord's phoenix client, like "9:46 PM · he/him".

• pronouns in gray, right after the timestamp in message headers (mobile); on desktop sunbird draws decorations under the message
• fallback: if pronoundb has nothing, uses the pronouns from the user's discord profile (`user_profile.pronouns`), learned passively from profile responses the client already fetches
• bulk lookups (up to 50 ids per request), cached on disk, misses retried after 5 minutes
• settings: message headers, member list, ignore bots, show own

## install

in sunbird's plugin settings, "install plugin", paste:

```
https://raw.githubusercontent.com/blavingadtheplushie/sunbird-pronoundb/main/pronoundb.wasm
```

## build

inside a clone of [sunbird-tools/sunbird](https://github.com/sunbird-tools/sunbird), copy `src/lib.rs` and `Cargo.toml` into `plugins/pronoundb/`, add `"pronoundb"` to `plugins/Cargo.toml`'s workspace members, then:

```bash
cd plugins
cargo +nightly build --release -p pronoundb
```

the plugin lands in `target/wasm32-unknown-unknown/release/pronoundb.wasm` (nightly with `rust-src`, wasm32-unknown-unknown target, per `plugins/.cargo/config.toml`), then wrap it as a component with sunbird's `plugin-pack` (wasm-opt 125) — sunbird's loader requires a wasmtime component, not a core module.

## how it works

- maps messages to authors: `MESSAGE_CREATE` / `MESSAGE_UPDATE` events, with a fallback reading the local `messages` table (same pattern as the official show-timeout-duration plugin)
- decorates `message-header` (the id is the message id): pronouns in gray after the timestamp on mobile, under the message on desktop
- `GET https://pronoundb.org/api/v2/lookup?platform=discord&ids=…` with a descriptive user-agent, per their api docs; results are cached in plugin storage as `{id: [sets]}`, misses are retried after 5 minutes
- observes `GET /users/{id}/profile` responses (grant `discord_read`) to learn `user_profile.pronouns` passively, zero extra requests
- pronoundb first, discord profile pronouns as fallback
- sets map to display text: he/him, she/her, they/them, it/its, any, ask, use name, other
