# sunbird-pronoundb

a [sunbird](https://sunbird.tools) plugin that shows people's pronouns from [pronoundb.org](https://pronoundb.org) next to their names in discord's phoenix client.

• next to author names in message headers
• next to names in the member and DM lists
• bulk lookups (up to 50 ids per request), cached on disk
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

the plugin lands in `target/wasm32-unknown-unknown/release/pronoundb.wasm` (nightly with `rust-src`, wasm32-unknown-unknown target, per `plugins/.cargo/config.toml`).

## how it works

- subscribes to `MESSAGE_CREATE` to learn user ids as they appear
- decorates `author-name` and `member-name`, the id is the user's
- on render, unknown ids are queued; `host.defer` starts the async lookup once the sync render returns
- `GET https://pronoundb.org/api/v2/lookup?platform=discord&ids=…` with a descriptive user-agent, per their api docs
- results are cached in plugin storage as `{id: [sets]}`, misses are retried after 5 minutes
- sets map to display text: he/him, she/her, they/them, it/its, any, ask, use name, other
