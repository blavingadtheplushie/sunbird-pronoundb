use std::{
    cell::RefCell,
    collections::{
        HashMap,
        HashSet,
    },
};

use sunbird::plugin::{
    discord::{
        Endpoint,
        Method,
        Request as DiscordRequest,
        Route,
        observe,
    },
    gateway::{
        Filter,
        Payload,
        Subscription,
        subscribe,
    },
    host::{
        defer,
        now,
    },
    http::{
        Method as HttpMethod,
        Request as HttpRequest,
        fetch,
    },
    json::{
        Kind,
        Value,
    },
    log::{
        Level,
        write,
    },
    storage,
    stores::{
        Cell,
        sql,
    },
    ui::{
        Decorator,
        Piece,
        Rendered,
        decorate,
    },
};
use sunbird_sdk::{
    Api,
    Decoration,
    Event,
};

#[derive(sunbird_sdk::Settings)]
struct Options {
    #[setting(
        key = "messageHeaders",
        title = "Show next to timestamps",
        description = "Grey pronouns after the time, like 9:46 PM · he/him",
        default = true
    )]
    message_headers: bool,
    #[setting(
        key = "memberList",
        title = "Show in the member list",
        description = "Next to each member's name, and in the DM list",
        default = true
    )]
    member_list: bool,
    #[setting(
        key = "ignoreBots",
        title = "Ignore bots",
        default = true
    )]
    ignore_bots: bool,
    #[setting(
        key = "showSelf",
        title = "Show my own",
        default = true
    )]
    show_self: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, sunbird_sdk::Tag)]
enum Hook {
    Header,
    Member,
    Fetch,
    Learn,
    Profile,
}

const API: &str = "https://pronoundb.org/api/v2/lookup?platform=discord&ids=";
const USER_AGENT: &str = "sunbird-pronoundb/0.2.0 (https://github.com/blavingadtheplushie)";
const CACHE_KEY: &str = "pronoundb";
const PROFILE_KEY: &str = "pronoundb-profile";
const RETRY_DELAY: u64 = 5 * 60 * 1000;
const MAX_BATCH: usize = 50;
const MAX_CACHE: usize = 10_000;
/// Grey, like the timestamp it follows.
const GREY: u32 = 0xFF949BA3;

/// The `en` locale sets, as PronounDB names them.
fn label(set: &str) -> Option<&'static str> {
    Some(match set {
        "he" => "he/him",
        "she" => "she/her",
        "they" => "they/them",
        "it" => "it/its",
        "any" => "any",
        "ask" => "ask",
        "avoid" => "use name",
        "other" => "other",
        _ => return None,
    })
}

/// The sets a user saved, as display text like `she/it`.
fn display(sets: &[String]) -> String {
    sets.iter()
        .filter_map(|set| label(set))
        .collect::<Vec<_>>()
        .join("/")
}

/// Discord profile pronouns, cleaned up: trimmed, and skipped when empty.
fn clean(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > 40 {
        return None;
    }
    Some(trimmed.to_owned())
}

#[derive(Default)]
struct State {
    /// Known PronounDB sets, `None` after a miss or while a lookup is in flight.
    users: HashMap<u64, Option<Vec<String>>>,
    /// Pronouns from Discord profiles, learned from responses the client fetches.
    profiles: HashMap<u64, String>,
    /// Message id to its author's user id.
    authors: HashMap<u64, u64>,
    /// Messages whose cache row was read already.
    read: HashSet<u64>,
    /// User ids whose lookup failed, and when to try them again.
    failed: HashMap<u64, u64>,
    /// Ids asked for by a decoration and not answered yet.
    pending: HashSet<u64>,
    bots: HashSet<u64>,
    self_id: Option<u64>,
    header: Option<Decorator>,
    member: Option<Decorator>,
    subscriptions: Vec<Subscription>,
    interceptor: Option<sunbird::plugin::discord::Interceptor>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// The PronounDB sets saved in the cache, as a JSON object of id to array of set names.
fn cache_json(state: &State) -> String {
    let items = state
        .users
        .iter()
        .filter_map(|(id, sets)| {
            let sets = sets.as_ref()?;
            if sets.is_empty() {
                return None;
            }
            let names = sets
                .iter()
                .map(|set| format!("\"{set}\""))
                .collect::<Vec<_>>()
                .join(",");
            Some(format!("\"{id}\":[{names}]"))
        })
        .collect::<Vec<_>>();
    format!("{{{}}}", items.join(","))
}

/// The Discord profile pronouns saved in the cache, as a JSON object of id to text.
fn profile_json(state: &State) -> String {
    let items = state
        .profiles
        .iter()
        .map(|(id, text)| format!("\"{id}\":{}", text.to_json()))
        .collect::<Vec<_>>();
    format!("{{{}}}", items.join(","))
}

fn read_cache() {
    let Some(json) = storage::get(CACHE_KEY) else {
        return;
    };
    let Some(data) = Value::parse(&json) else {
        return;
    };
    if data.kind() != Kind::Object {
        return;
    }
    STATE.with_borrow_mut(|state| {
        for (id, sets) in data.entries() {
            let Ok(id) = id.parse::<u64>() else {
                continue;
            };
            let sets: Vec<String> = sets
                .items()
                .into_iter()
                .filter_map(|set| set.text())
                .filter(|set| label(set).is_some())
                .collect();
            if state.users.len() < MAX_CACHE {
                state.users.insert(id, Some(sets));
            }
        }
    });
    let Some(json) = storage::get(PROFILE_KEY) else {
        return;
    };
    let Some(data) = Value::parse(&json) else {
        return;
    };
    if data.kind() != Kind::Object {
        return;
    }
    STATE.with_borrow_mut(|state| {
        for (id, text) in data.entries() {
            let Ok(id) = id.parse::<u64>() else {
                continue;
            };
            if let Some(text) = text.text().and_then(|text| clean(&text))
                && state.profiles.len() < MAX_CACHE
            {
                state.profiles.insert(id, text);
            }
        }
    });
}

fn write_cache() {
    STATE.with_borrow(|state| {
        let _ = storage::set(CACHE_KEY, &cache_json(state));
        let _ = storage::set(PROFILE_KEY, &profile_json(state));
    });
}

/// The pronouns to draw for `user_id`, PronounDB first, then the Discord profile.
fn shown(user_id: u64) -> Option<String> {
    let options = Options::load();
    STATE.with_borrow(|state| {
        if (state.bots.contains(&user_id) && options.ignore_bots)
            || (state.self_id == Some(user_id) && !options.show_self)
        {
            return None;
        }
        state
            .users
            .get(&user_id)
            .cloned()
            .flatten()
            .filter(|sets| !sets.is_empty())
            .map(|sets| display(&sets))
            .or_else(|| state.profiles.get(&user_id).cloned())
    })
}

/// Queues a lookup for every id nothing is known about yet.
fn queue(ids: &[u64]) {
    let now = now();
    let mut batch = Vec::new();
    STATE.with_borrow_mut(|state| {
        for id in ids {
            if state.users.contains_key(id)
                || state.profiles.contains_key(id)
                || state.pending.contains(id)
                || state
                    .failed
                    .get(id)
                    .is_some_and(|at| now.saturating_sub(*at) < RETRY_DELAY)
            {
                continue;
            }
            if batch.len() < MAX_BATCH {
                state.pending.insert(*id);
                batch.push(*id);
            }
        }
    });
    if let Some(first) = batch.first() {
        defer(Hook::Fetch.into(), *first);
    }
}

async fn lookup(ids: &[u64]) {
    let query = ids
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let response = fetch(HttpRequest {
        method: HttpMethod::Get,
        url: format!("{API}{query}"),
        headers: vec![("User-Agent".to_owned(), USER_AGENT.to_owned())],
        body: None,
    })
    .await;
    let Ok(response) = response else {
        miss(ids);
        return;
    };
    if response.status != 200 {
        write(
            Level::Warn,
            &format!("pronoundb answered {}", response.status),
        );
        miss(ids);
        return;
    }
    let body = String::from_utf8_lossy(&response.body);
    let Some(data) = Value::parse(&body) else {
        write(Level::Warn, "pronoundb answered something that is not JSON");
        miss(ids);
        return;
    };
    if data.kind() != Kind::Object {
        miss(ids);
        return;
    }
    let learned: Vec<u64> = STATE.with_borrow_mut(|state| {
        let mut learned = Vec::new();
        for id in ids {
            state.pending.remove(id);
            let sets = data
                .get(&id.to_string())
                .and_then(|user| user.get("sets"))
                .and_then(|sets| sets.get("en"))
                .map(|sets| {
                    sets.items()
                        .into_iter()
                        .filter_map(|set| set.text())
                        .filter(|set| label(set).is_some())
                        .collect::<Vec<String>>()
                });
            match sets {
                Some(sets) => {
                    state.users.insert(*id, Some(sets));
                    learned.push(*id);
                },
                None => {
                    state.users.insert(*id, None);
                },
            }
        }
        while state.users.len() > MAX_CACHE {
            let Some(id) = state.users.keys().next().copied() else {
                break;
            };
            state.users.remove(&id);
        }
        learned
    });
    if !learned.is_empty() {
        write_cache();
        invalidate_users(&learned);
    }
}

fn miss(ids: &[u64]) {
    let at = now();
    let retry: Vec<u64> = STATE.with_borrow_mut(|state| {
        ids.iter()
            .filter(|id| {
                state.pending.remove(id);
                state.failed.insert(**id, at);
                state.users.get(*id).is_none()
            })
            .copied()
            .collect()
    });
    if !retry.is_empty() {
        invalidate_users(&retry);
    }
}

/// Asks again for every message of the given users, and their member rows.
fn invalidate_users(ids: &[u64]) {
    STATE.with_borrow(|state| {
        let messages: Vec<u64> = state
            .authors
            .iter()
            .filter(|(_, author)| ids.contains(author))
            .map(|(message, _)| *message)
            .collect();
        for message in messages {
            if let Some(decorator) = state.header.as_ref() {
                decorator.invalidate(Some(message));
            }
        }
        for id in ids {
            if let Some(decorator) = state.member.as_ref() {
                decorator.invalidate(Some(*id));
            }
        }
    });
}

/// Asks again for every message of `user`.
fn invalidate_user(user: u64) {
    invalidate_users(&[user]);
}

/// The author of message `id`, from the gateway or the client's cache.
async fn author_of(id: u64) -> Option<u64> {
    if !STATE.with_borrow(|state| state.authors.contains_key(&id)) {
        let query = "SELECT CAST(v AS TEXT) FROM messages WHERE k LIKE ? LIMIT 1";
        let rows = sql(query.to_owned(), vec![format!("%:{id:020}")])
            .await
            .ok()?;
        let text = match rows
            .rows
            .into_iter()
            .next()?
            .into_iter()
            .next()?
        {
            Cell::Text(text) => text,
            Cell::Blob(bytes) => String::from_utf8(bytes).ok()?,
            _ => return None,
        };
        let author = Value::parse(&text)
            .and_then(|message| {
                message
                    .get("author")
                    .and_then(|author| author.get("id"))
                    .and_then(|id| id.text())
                    .and_then(|text| text.parse::<u64>().ok())
            });
        if let Some(author) = author {
            STATE.with_borrow_mut(|state| {
                state.authors.insert(id, author);
            });
        }
    }
    STATE.with_borrow(|state| state.authors.get(&id).copied())
}

/// The pronouns drawn next to a timestamp, in grey.
fn render_header(message_id: u64) -> Option<Rendered> {
    let author = STATE.with_borrow(|state| state.authors.get(&message_id).copied());
    let author = match author {
        Some(author) => Some(author),
        None => {
            // The cache read is async; ask again once it answers.
            let queued = STATE.with_borrow_mut(|state| state.read.insert(message_id));
            if queued {
                defer(Hook::Learn.into(), message_id);
            }
            None
        },
    }?;
    match shown(author) {
        Some(pronouns) => Some(Rendered {
            pieces: vec![Piece {
                text: format!("· {pronouns}"),
                color: Some(GREY),
                icons: vec![],
            }],
            tint: None,
        }),
        None => {
            queue(&[author]);
            None
        },
    }
}

/// The pronouns drawn next to a name in the member and DM lists.
fn render_member(user_id: u64) -> Option<Rendered> {
    match shown(user_id) {
        Some(pronouns) => Some(Rendered {
            pieces: vec![Piece {
                text: pronouns,
                color: None,
                icons: vec![],
            }],
            tint: None,
        }),
        None => {
            queue(&[user_id]);
            None
        },
    }
}

fn sync() {
    let options = Options::load();
    STATE.with_borrow_mut(|state| {
        if options.message_headers && state.header.is_none() {
            state.header =
                decorate(Hook::Header.into(), Decoration::MessageHeader.name(), 0).ok();
        }
        if !options.message_headers {
            state.header = None;
        }
        if options.member_list && state.member.is_none() {
            state.member =
                decorate(Hook::Member.into(), Decoration::MemberName.name(), 0).ok();
        }
        if !options.member_list {
            state.member = None;
        }
    });
}

struct PronounDb;

#[sunbird_sdk::plugin(
    tags: Hook,
    settings: Options,
    grants: [gateway, http, discord_read],
    description: "Shows people's pronouns from pronoundb.org next to timestamps",
    version: "0.2.0",
    author: "blavingad",
    warning: "Fetches pronouns from pronoundb.org for users you see"
)]
impl Plugin for PronounDb {
    async fn init() -> Result<(), String> {
        read_cache();
        sync();
        let all = Filter {
            channel: None,
            guild: None,
            author: None,
        };
        let subscriptions = vec![
            subscribe(Hook::Learn.into(), Event::MessageCreate.name(), all)
                .map_err(|err| err.name().to_owned())?,
            subscribe(Hook::Learn.into(), Event::MessageUpdate.name(), all)
                .map_err(|err| err.name().to_owned())?,
        ];
        // Profile responses the client fetches anyway, to learn Discord pronouns.
        let interceptor = observe(
            Hook::Profile.into(),
            &Route {
                method: Some(Method::Get),
                endpoint: Endpoint::Named(Api::Profile.name().to_owned()),
            },
        );
        STATE.with_borrow_mut(|state| {
            state.subscriptions = subscriptions;
            state.interceptor = Some(interceptor);
            state.self_id = sunbird::plugin::host::current_user();
        });
        Ok(())
    }

    async fn gateway_event(_tag: Hook, payload: &Payload) {
        let Some(message) = payload.message() else {
            return;
        };
        let Some(id) = message.id() else {
            return;
        };
        let Some(author) = message.author() else {
            return;
        };
        let Some(user) = author.id() else {
            return;
        };
        if author.bot() {
            STATE.with_borrow_mut(|state| {
                state.bots.insert(user);
            });
            return;
        }
        STATE.with_borrow_mut(|state| {
            state.authors.insert(id, user);
        });
        if shown(user).is_none() {
            queue(&[user]);
        }
    }

    async fn discord_response(
        _tag: Hook,
        request: DiscordRequest,
        status: u16,
        body: &sunbird::plugin::entities::Body,
    ) {
        if !(200..300).contains(&status) {
            return;
        }
        // `/users/{user}/profile`, with `@me` as the signed-in user's id.
        let Some(rest) = request.path.strip_prefix("/users/") else {
            return;
        };
        let Some((id, tail)) = rest.split_once('/') else {
            return;
        };
        if !tail.starts_with("profile") {
            return;
        }
        let id = if id == "@me" {
            match STATE.with_borrow(|state| state.self_id) {
                Some(id) => id,
                None => return,
            }
        } else if id.chars().all(|ch| ch.is_ascii_digit()) {
            match id.parse::<u64>() {
                Ok(id) => id,
                Err(_) => return,
            }
        } else {
            return;
        };
        let Some(text) = body.text() else {
            return;
        };
        let Some(data) = Value::parse(&text) else {
            return;
        };
        let pronouns = data
            .get("user_profile")
            .and_then(|profile| profile.get("pronouns"))
            .and_then(|value| value.text());
        let learned = STATE.with_borrow_mut(|state| {
            match pronouns.and_then(|text| clean(&text)) {
                Some(pronouns) => state.profiles.insert(id, pronouns).is_none(),
                None => state.profiles.remove(&id).is_some(),
            }
        });
        if learned {
            write_cache();
            invalidate_user(id);
        }
    }

    fn render(tag: Hook, id: u64) -> Option<Rendered> {
        match tag {
            Hook::Header => render_header(id),
            Hook::Member => render_member(id),
            _ => None,
        }
    }

    async fn deferred(tag: Hook, id: u64) {
        match tag {
            Hook::Fetch => {
                let batch: Vec<u64> = STATE.with_borrow_mut(|state| {
                    let mut batch: Vec<u64> = state.pending.iter().copied().collect();
                    batch.sort_unstable();
                    batch.truncate(MAX_BATCH);
                    batch
                });
                if batch.is_empty() {
                    return;
                }
                lookup(&batch).await;
            },
            Hook::Learn => {
                if let Some(author) = author_of(id).await
                    && shown(author).is_none()
                {
                    queue(&[author]);
                }
                STATE.with_borrow(|state| {
                    if state.authors.contains_key(&id) {
                        if let Some(decorator) = state.header.as_ref() {
                            decorator.invalidate(Some(id));
                        }
                    }
                });
            },
            _ => {},
        }
    }

    async fn setting_changed(_key: OptionsKey, _options: Options) {
        sync();
    }
}
