use std::{
    cell::RefCell,
    collections::{
        HashMap,
        HashSet,
    },
};

use sunbird::plugin::{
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
    ui::{
        Decorator,
        Piece,
        Rendered,
        decorate,
    },
};
use sunbird_sdk::{
    Decoration,
    Event,
};

#[derive(sunbird_sdk::Settings)]
struct Options {
    #[setting(
        key = "messageHeaders",
        title = "Show in message headers",
        description = "Next to each author's name",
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
    Author,
    Member,
    Fetch,
    Learn,
}

const API: &str = "https://pronoundb.org/api/v2/lookup?platform=discord&ids=";
const USER_AGENT: &str = "sunbird-pronoundb/0.1.0 (https://github.com/blavingadtheplushie)";
const CACHE_KEY: &str = "pronoundb";
const RETRY_DELAY: u64 = 5 * 60 * 1000;
const MAX_BATCH: usize = 50;
const MAX_CACHE: usize = 10_000;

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

#[derive(Default)]
struct State {
    /// Known pronouns, `None` after a miss or while a lookup is in flight.
    users: HashMap<u64, Option<Vec<String>>>,
    /// User ids whose lookup failed, and when to try them again.
    failed: HashMap<u64, u64>,
    /// Ids asked for by a decoration and not answered yet.
    pending: HashSet<u64>,
    bots: HashSet<u64>,
    self_id: Option<u64>,
    author: Option<Decorator>,
    member: Option<Decorator>,
    subscription: Option<Subscription>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// The sets saved in the cache, as a JSON object of id to array of set names.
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
}

fn write_cache() {
    STATE.with_borrow(|state| {
        let _ = storage::set(CACHE_KEY, &cache_json(state));
    });
}

fn shown(user_id: u64) -> Option<Vec<String>> {
    let options = Options::load();
    STATE.with_borrow(|state| {
        if (state.bots.contains(&user_id) && options.ignore_bots)
            || (state.self_id == Some(user_id) && !options.show_self)
        {
            return None;
        }
        state.users.get(&user_id).cloned().flatten()
    })
}

/// Queues a lookup for every id nothing is known about yet.
fn queue(ids: &[u64]) {
    let now = now();
    let mut batch = Vec::new();
    STATE.with_borrow_mut(|state| {
        for id in ids {
            if state.users.contains_key(id)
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
        invalidate(&learned);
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
        invalidate(&retry);
    }
}

fn invalidate(ids: &[u64]) {
    STATE.with_borrow(|state| {
        for id in ids {
            if let Some(decorator) = state.author.as_ref() {
                decorator.invalidate(Some(*id));
            }
            if let Some(decorator) = state.member.as_ref() {
                decorator.invalidate(Some(*id));
            }
        }
    });
}

fn render(user_id: u64) -> Option<Rendered> {
    if let Some(sets) = shown(user_id) {
        if sets.is_empty() {
            return None;
        }
        return Some(Rendered {
            pieces: vec![Piece {
                text: display(&sets),
                color: None,
                icons: vec![],
            }],
            tint: None,
        });
    }
    queue(&[user_id]);
    None
}

fn sync() {
    let options = Options::load();
    STATE.with_borrow_mut(|state| {
        if options.message_headers && state.author.is_none() {
            state.author =
                decorate(Hook::Author.into(), Decoration::AuthorName.name(), 0).ok();
        }
        if !options.message_headers {
            state.author = None;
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
    grants: [gateway, http],
    description: "Shows people's pronouns from pronoundb.org next to names",
    version: "0.1.0",
    author: "blavingad",
    warning: "Fetches pronouns from pronoundb.org for users you see",
)]
impl Plugin for PronounDb {
    async fn init() -> Result<(), String> {
        read_cache();
        sync();
        let subscription = subscribe(
            Hook::Learn.into(),
            Event::MessageCreate.name(),
            Filter {
                channel: None,
                guild: None,
                author: None,
            },
        )
        .map_err(|err| err.name().to_owned())?;
        STATE.with_borrow_mut(|state| {
            state.subscription = Some(subscription);
            state.self_id = sunbird::plugin::host::current_user();
        });
        Ok(())
    }

    async fn gateway_event(_tag: Hook, payload: &Payload) {
        let Some(message) = payload.message() else {
            return;
        };
        let Some(author) = message.author() else {
            return;
        };
        let Some(id) = author.id() else {
            return;
        };
        if author.bot() {
            STATE.with_borrow_mut(|state| {
                state.bots.insert(id);
            });
            return;
        }
        if shown(id).is_none() {
            queue(&[id]);
        }
    }

    fn render(tag: Hook, id: u64) -> Option<Rendered> {
        match tag {
            Hook::Author | Hook::Member => render(id),
            _ => None,
        }
    }

    async fn deferred(tag: Hook, _id: u64) {
        if tag != Hook::Fetch {
            return;
        }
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
    }

    async fn setting_changed(_key: OptionsKey, _options: Options) {
        sync();
    }
}
