//! The mod's entry points for the game's helpers (`helpers/*.rs`), and its small API for other
//! mods. Everything runs on the server thread; the state sits behind one mutex.
//!
//! For other mods (as `horizon_client::tab::...`): [`register_integration`] (permissions, groups,
//! prefixes, vanish, Bedrock), [`parse`] (TAB placeholders for an online player) and the TAB
//! expansion's values (`%tab_tabprefix%`... when `placeholders.register-tab-expansion` is on).

use crate::horizon_tab::commands::{self, Output, Seg, Sender};
use crate::horizon_tab::engine::{Engine, PlayerIn};
use crate::horizon_tab::out::Packet;
use crate::horizon_tab::placeholders::{self, Player, Server};
use crate::horizon_tab::properties::VALID_PROPERTIES;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, RwLock};

pub use crate::horizon_tab::integration::{
    host_permission_answer, host_permission_requests, register as register_integration,
    unregister as unregister_integration, Integration,
};

/// The permission nodes a `/tab` command can ask about, so the glue can have the game's answers in
/// before the command runs (a command cannot wait for the next tick).
pub fn command_permission_nodes() -> Vec<String> {
    let mut nodes: Vec<String> = [
        "tab.admin",
        "tab.tabcomplete",
        "tab.announce.bar",
        "tab.announce.scoreboard",
        "tab.bossbar.toggle",
        "tab.bossbar.toggle.other",
        "tab.cpu",
        "tab.debug",
        "tab.dump",
        "tab.groupinfo",
        "tab.grouplist",
        "tab.mysql.download",
        "tab.mysql.upload",
        "tab.nametag.view",
        "tab.nametag.view.other",
        "tab.nametag.visibility",
        "tab.nametag.visibility.other",
        "tab.parse",
        "tab.reload",
        "tab.remove",
        "tab.send.bar",
        "tab.scoreboard.show",
        "tab.scoreboard.show.other",
        "tab.scoreboard.toggle",
        "tab.scoreboard.toggle.other",
        "tab.setcollision",
    ]
    .iter()
    .map(|n| (*n).to_owned())
    .collect();
    nodes.extend(VALID_PROPERTIES.iter().map(|p| format!("tab.change.{p}")));
    nodes
}

/// The `tab.group.<name>` nodes the config can ask about (`assign-groups-by-permissions`): the names in
/// `primary-group-finding-list` and the groups of `groups.yml`, read from `<config_dir>/../plugins/TAB/`.
pub fn group_permission_nodes(config_dir: &Path) -> Vec<String> {
    let dir = files_dir(config_dir);
    let read = |name: &str| {
        std::fs::read_to_string(dir.join(name))
            .ok()
            .and_then(|t| crate::horizon_tab::yaml::parse(&t).ok())
    };
    let mut groups: Vec<String> = read("config.yml")
        .map(|y| y.get("primary-group-finding-list").str_list())
        .unwrap_or_default();
    if let Some(y) = read("groups.yml") {
        groups.extend(y.keys().into_iter().filter(|k| k != "_DEFAULT_"));
    }
    groups.sort();
    groups.dedup();
    groups.into_iter().map(|g| format!("tab.group.{g}")).collect()
}

/// The permission nodes the configuration can ask about: those of `permission:<node>` and
/// `!permission:<node>` conditions and of `PERMISSIONS:` sorting types, read from `config.yml`,
/// `groups.yml` and `users.yml`. The game refuses a typed query of an undeclared node, so each one
/// is declared here like the others.
pub fn condition_permission_nodes(config_dir: &Path) -> Vec<String> {
    let dir = files_dir(config_dir);
    let mut nodes = Vec::new();
    for file in ["config.yml", "groups.yml", "users.yml"] {
        let text = std::fs::read_to_string(dir.join(file)).unwrap_or_default();
        nodes.extend(permission_nodes_in(&text));
    }
    nodes.sort();
    nodes.dedup();
    nodes
}

/// The text up to the first character that ends a condition or list element
/// (space, quote, `|`, `&`, brackets, `=`, `,`, `#`).
fn node_text(rest: &str, extra_end: &[char]) -> String {
    rest.chars()
        .take_while(|c| {
            !c.is_whitespace() && !matches!(c, '|' | '&' | '\'' | '"' | '(' | ')' | '=' | ',' | '#') && !extra_end.contains(c)
        })
        .collect()
}

/// The nodes after each `permission:` (any case) in `text`, and the nodes of each `PERMISSIONS:a|b,c`
/// sorting line (lower case, as the sorting asks for them). Nodes with a placeholder are skipped (the
/// game declares those late, when they are first asked).
pub fn permission_nodes_in(text: &str) -> Vec<String> {
    let mut nodes = Vec::new();
    let lower = text.to_ascii_lowercase();
    // ASCII lower-casing keeps every byte offset, so `lower` indexes `text` as well.
    let mut from = 0;
    while let Some(at) = lower[from..].find("permission:") {
        let start = from + at + "permission:".len();
        let node = node_text(&text[start..], &[]);
        if !node.is_empty() && !node.contains('%') && !node.contains('{') {
            nodes.push(node);
        }
        from = start;
    }
    let mut from = 0;
    while let Some(at) = lower[from..].find("permissions:") {
        let start = from + at + "permissions:".len();
        // The list runs to the end of the line or the closing quote / comment.
        let line = text[start..].lines().next().unwrap_or("");
        let list: String = line.chars().take_while(|c| !matches!(c, '\'' | '"' | '#')).collect();
        for node in list.split([',', '|']).map(|n| n.trim().to_lowercase()) {
            if !node.is_empty() && !node.contains('%') && !node.contains('{') && !node.contains(char::is_whitespace) {
                nodes.push(node);
            }
        }
        from = start;
    }
    nodes.sort();
    nodes.dedup();
    nodes
}

/// A packet the game is about to send `viewer` was seen on its way out (the glue hands the parts
/// of a clientbound packet it understands here). Each function answers what TAB wants instead, or
/// `None`/`false` to let the packet pass.
pub fn guard_team(viewer: u128, team: &str, players: &[String]) -> bool {
    let guard = state().lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref().is_some_and(|s| s.engine.guard_team(viewer, team, players))
}

/// Whether any part of the guard is on (name tag teams, ping spoof, spectator fix), so the glue
/// has the engine hold the watched packets only when TAB would use them.
pub fn guard_needed() -> bool {
    let guard = state().lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref().is_some_and(|s| {
        s.engine.cfg.teams.enabled || s.engine.cfg.ping_spoof.is_some() || s.engine.cfg.prevent_spectator_effect
    })
}

/// The latency TAB's ping spoof shows, if it is on.
pub fn guard_latency() -> Option<i32> {
    let guard = state().lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref().and_then(|s| s.engine.guard_latency())
}

/// The game mode to show `viewer` for `uuid` instead of `mode` (spectators as survival).
pub fn guard_game_mode(viewer: u128, uuid: u128, mode: i32) -> Option<i32> {
    let guard = state().lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref().and_then(|s| s.engine.guard_game_mode(viewer, uuid, mode))
}

/// The display name `viewer` was last sent for `uuid`, when another sender's packet carries a
/// different one.
pub fn guard_display_name(viewer: u128, uuid: u128) -> Option<Value> {
    let guard = state().lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref().and_then(|s| s.engine.guard_display_name(viewer, uuid))
}

/// An entry-add packet to `viewer` carries a profile name for `uuid` (a nick plugin's rename):
/// the teams and scores name the new entry from the next tick on.
pub fn guard_entry_name(viewer: u128, uuid: u128, name: &str) {
    if let Some(s) = state().lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        if s.engine.set_entry_name(viewer, uuid, name) {
            s.engine.debug_note(&format!("Processing name change of player {uuid:032x} to {name}"));
        }
    }
}

/// The (viewer, target) pairs whose line of sight the opaque name tag mode needs this round.
pub fn opaque_pairs() -> Vec<(u128, u128)> {
    match state().lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        Some(s) => s.engine.opaque_pairs(),
        None => Vec::new(),
    }
}

/// The game's line-of-sight answers for those pairs.
pub fn set_occlusion(results: &[(u128, u128, bool)]) {
    if let Some(s) = state().lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        s.engine.set_occlusion(results);
    }
}

/// `viewer` respawned: forget what their client holds from us, so the next tick sends it again.
pub fn player_respawned(viewer: u128) {
    if let Some(s) = state().lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        s.engine.forget_viewer(viewer);
    }
}

struct State {
    engine: Engine,
    started_ms: i64,
    /// Packets a command produced, sent with the next tick (a command runs inside a player's hook,
    /// where the other players may be out of reach).
    pending: Vec<Packet>,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Whether [`start`] ran.
pub fn started() -> bool {
    state().lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

/// When [`start`] ran (ms since the epoch), for `%server_uptime%`.
pub fn started_ms() -> i64 {
    state()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|s| s.started_ms)
        .unwrap_or_else(now_ms)
}

/// This process's resident memory and the machine's total memory, in MB (Linux `/proc`; zeros
/// elsewhere). A JVM's `-Xmx` has no equivalent here, so `%memory-max%` is the machine's memory
/// unless `HORIZON_TAB_MEMORY_MAX_MB` is set.
pub fn process_memory_mb() -> (u64, u64) {
    let field = |text: &str, key: &str| -> Option<u64> {
        text.lines()
            .find(|l| l.starts_with(key))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|kb| kb.parse::<u64>().ok())
            .map(|kb| kb / 1024)
    };
    let used = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|t| field(&t, "VmRSS:"))
        .unwrap_or(0);
    let max = std::env::var("HORIZON_TAB_MEMORY_MAX_MB")
        .ok()
        .and_then(|v| v.parse().ok())
        .or_else(|| {
            std::fs::read_to_string("/proc/meminfo")
                .ok()
                .and_then(|t| field(&t, "MemTotal:"))
        })
        .unwrap_or(0);
    (used, max)
}

fn state() -> &'static Mutex<Option<State>> {
    static S: OnceLock<Mutex<Option<State>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(None))
}

/// The display names the game's own player list packets should carry (read by the hub).
fn list_names() -> &'static RwLock<HashMap<u128, Value>> {
    static N: OnceLock<RwLock<HashMap<u128, Value>>> = OnceLock::new();
    N.get_or_init(|| RwLock::new(HashMap::new()))
}

fn tab_values() -> &'static RwLock<HashMap<u128, HashMap<String, String>>> {
    static V: OnceLock<RwLock<HashMap<u128, HashMap<String, String>>>> = OnceLock::new();
    V.get_or_init(|| RwLock::new(HashMap::new()))
}

/// The folder TAB's files live in: `plugins/TAB/` of the server (the parent of the config folder
/// the game hands over, so `<server>/config` gives `<server>/plugins/TAB`). Read only: nothing is
/// written here, so a missing file is read as absent (the built-in defaults are used in memory).
pub fn files_dir(config_dir: &Path) -> PathBuf {
    config_dir.parent().unwrap_or(config_dir).join("plugins").join("TAB")
}

/// Starts the mod: loads TAB's files from `plugins/TAB/` as they are. Log lines to print.
pub fn start(config_dir: &Path) -> Vec<String> {
    let dir = files_dir(config_dir);
    let mut log = Vec::new();
    let engine = Engine::load(&dir);
    log.extend(engine.warnings.iter().cloned());
    for name in ["config.yml", "groups.yml", "animations.yml", "messages.yml", "users.yml"] {
        if !dir.join(name).exists() {
            log.push(format!("{} missing: built-in defaults in memory, nothing written", dir.join(name).display()));
        }
    }
    for flag in &engine.cfg.proxy_only_on {
        log.push(format!("{flag} is a proxy option: ignored on this backend"));
    }
    if engine.cfg.register_tab_expansion {
        register_tab_expansion();
    }
    log.push(format!("loaded from {}", dir.display()));
    *state().lock().unwrap_or_else(|e| e.into_inner()) = Some(State {
        engine,
        started_ms: now_ms(),
        pending: Vec::new(),
    });
    log
}

/// One server tick: the packets to send.
pub fn tick(now_ms: i64, server: Server, players: Vec<PlayerIn>) -> Vec<Packet> {
    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    let Some(s) = guard.as_mut() else { return Vec::new() };
    let mut packets = std::mem::take(&mut s.pending);
    packets.extend(s.engine.tick(now_ms, server, players));
    *list_names().write().unwrap_or_else(|e| e.into_inner()) = s.engine.list_names();
    crate::horizon_tab::integration::host_permissions_retain(&s.engine.all_players().iter().map(|p| p.p.uuid).collect());
    if s.engine.cfg.register_tab_expansion {
        let mut values = HashMap::new();
        for p in s.engine.all_players() {
            let Some(i) = s.engine.index_of(p.p.uuid) else { continue };
            let mut m = HashMap::new();
            for prop in VALID_PROPERTIES {
                let (raw, _) = s.engine.property_of(i, prop);
                m.insert(format!("{prop}_raw"), raw.clone());
                m.insert(prop.to_owned(), s.engine.parse_for(i, &raw));
            }
            m.insert(
                "scoreboard_visible".into(),
                if s.engine.scoreboard_shown(i) {
                    "Enabled"
                } else {
                    "Disabled"
                }
                .into(),
            );
            m.insert(
                "bossbar_visible".into(),
                if s.engine.bossbar_shown(i) {
                    "Enabled"
                } else {
                    "Disabled"
                }
                .into(),
            );
            m.insert("group".into(), p.group.clone());
            values.insert(p.p.uuid, m);
        }
        *tab_values().write().unwrap_or_else(|e| e.into_inner()) = values;
    }
    packets
}

/// One `proxy-support` message (Base64) a transport received from the channel [`proxy_channel`] names.
pub fn proxy_message(raw: &str) {
    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = guard.as_mut() {
        s.engine.proxy_receive(raw);
    }
}

/// `(type, channel name, broker url, rabbitmq exchange)` of the `proxy-support` feature, None when it is off.
/// The URL is the Redis or RabbitMQ one, by type.
pub fn proxy_config() -> Option<(String, String, String, String)> {
    let guard = state().lock().unwrap_or_else(|e| e.into_inner());
    let c = guard.as_ref()?.engine.cfg.proxy_support.as_ref()?;
    let url = if c.kind == "RABBITMQ" { c.rabbitmq_url.clone() } else { c.redis_url.clone() };
    Some((c.kind.clone(), c.channel.clone(), url, c.rabbitmq_exchange.clone()))
}

/// The `proxy-support` channel and the messages to send on it (None: the feature is off).
pub fn proxy_outbox() -> Option<(String, Vec<String>)> {
    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    guard.as_mut()?.engine.proxy_outbox()
}

/// One `tab:bridge-6` message from TAB on the proxy for a player's connection. Scoreboard messages
/// answer with packets (sent with the next tick's); the answers wait in [`bridge_outbox`].
pub fn bridge_message(player: u128, bytes: &[u8]) {
    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = guard.as_mut() {
        let packets = s.engine.bridge_receive(player, bytes);
        s.pending.extend(packets);
    }
}

/// The `(player, bytes)` answers for the proxy's TAB, to send on `tab:bridge-6`.
pub fn bridge_outbox() -> Vec<(u128, Vec<u8>)> {
    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    guard.as_mut().map(|s| s.engine.bridge_outbox()).unwrap_or_default()
}

/// The display name for the game's own player info entry of `uuid`, when TAB formats it.
pub fn list_name(uuid: u128) -> Option<Value> {
    list_names()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&uuid)
        .cloned()
}

/// Another sender (a nickname change) replaced `uuid`'s display name on every client.
pub fn display_name_overwritten(uuid: u128) {
    if let Some(s) = state().lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        s.engine.display_name_overwritten(uuid);
    }
}

/// A literal word the client can complete: lowercase letters, digits, `_` and `-` (the usage parser's rule).
fn literal_word(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || "_-".contains(ch))
}

/// The commands to register: (usage, operator level). Permission nodes are checked when run.
/// Whether the word being typed after `/<root>` is a `player_name` slot of one of `usages` (the TAB usage strings).
/// `args` are the words typed after the root, the last one being the word in progress. The words before it must
/// match a usage (a `<...>` slot takes any word); the slot itself must be a `<name:player_name>` one.
pub fn player_name_expected(usages: &[String], root: &str, args: &[&str]) -> bool {
    let Some(current) = args.len().checked_sub(1) else {
        return false;
    };
    usages.iter().any(|usage| {
        let tokens: Vec<&str> = usage.split_whitespace().collect();
        if tokens.first().is_none_or(|t| !t.eq_ignore_ascii_case(root)) || tokens.len() <= current + 1 {
            return false;
        }
        let before_match = args[..current].iter().enumerate().all(|(i, word)| {
            let token = tokens[i + 1];
            token.starts_with('<') || token.eq_ignore_ascii_case(word)
        });
        before_match && tokens[current + 1].starts_with('<') && tokens[current + 1].ends_with(":player_name>")
    })
}

/// One usage per sub-command path with typed arguments, so the client completes the words and the
/// fixed choices itself. The `text` catch-all comes last: free text and unknown words still reach
/// `/tab`'s own help and messages. Every usage dispatches to the same `commands::tab` code.
pub fn commands() -> Vec<(String, u8)> {
    let guard = state().lock().unwrap_or_else(|e| e.into_inner());
    let mut u: Vec<String> = [
        "tab reload",
        "tab groups",
        "tab debug",
        "tab cpu",
        "tab dump",
        "tab dump <player:player>",
        "tab parse me <placeholder:text>",
        "tab parse <player:player> <placeholder:text>",
        "tab mysql",
        "tab mysql upload",
        "tab mysql download",
        "tab setcollision <player:player> true",
        "tab setcollision <player:player> false",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    // `player`/`playeruuid` take an offline name too (`player_name`); `group` takes a group name.
    for (root, kind) in [("player", "player_name"), ("playeruuid", "player_name"), ("group", "word")] {
        u.push(format!("tab {root} <name:{kind}>"));
        u.push(format!("tab {root} <name:{kind}> remove"));
        for p in crate::horizon_tab::commands::COMMAND_PROPERTIES {
            u.push(format!("tab {root} <name:{kind}> {p} [value:text]"));
        }
    }
    let mut boards: Vec<String> = Vec::new();
    let mut bars: Vec<String> = Vec::new();
    let mut announce_bars: Vec<String> = Vec::new();
    if let Some(s) = guard.as_ref() {
        let c = &s.engine.cfg;
        boards = c.scoreboard.boards.iter().map(|b| b.name.clone()).filter(|n| literal_word(n)).collect();
        bars = c.bossbar.bars.iter().map(|b| b.name.clone()).filter(|n| literal_word(n)).collect();
        announce_bars = c
            .bossbar
            .bars
            .iter()
            .filter(|b| b.announcement)
            .map(|b| b.name.clone())
            .filter(|n| literal_word(n))
            .collect();
        // The toggle commands (`/sb`, `/bossbar` by default) forward to `/tab <feature> toggle`.
        for (enabled, cmd) in [
            (c.scoreboard.enabled, &c.scoreboard.toggle_command),
            (c.bossbar.enabled, &c.bossbar.toggle_command),
        ] {
            let word = cmd.trim().trim_start_matches('/').to_ascii_lowercase();
            if enabled && word != "tab" && literal_word(&word) {
                u.push(word.clone());
                u.push(format!("{word} -s"));
                u.push(format!("{word} <player:player>"));
                u.push(format!("{word} <player:player> -s"));
            }
        }
    }
    // `[on|off|toggle] [player] [-s]`, the same shape for both features.
    for root in ["scoreboard", "bossbar"] {
        for action in ["on", "off", "toggle"] {
            u.push(format!("tab {root} {action}"));
            u.push(format!("tab {root} {action} -s"));
            u.push(format!("tab {root} {action} <player:player>"));
            u.push(format!("tab {root} {action} <player:player> -s"));
        }
    }
    // `scoreboard show <name> [player]`, `scoreboard announce <name> <length>`.
    for name in &boards {
        u.push(format!("tab scoreboard show {name}"));
        u.push(format!("tab scoreboard show {name} <player:player>"));
        u.push(format!("tab scoreboard announce {name} <length:integer>"));
    }
    u.push("tab scoreboard show <name:word>".to_owned());
    u.push("tab scoreboard show <name:word> <player:player>".to_owned());
    u.push("tab scoreboard announce <name:word> <length:integer>".to_owned());
    // `bossbar announce <bar> <length>`, `bossbar send <player> <bar> <length>`.
    for name in &announce_bars {
        u.push(format!("tab bossbar announce {name} <length:integer>"));
    }
    u.push("tab bossbar announce <name:word> <length:integer>".to_owned());
    for name in &bars {
        u.push(format!("tab bossbar send <player:player> {name} <length:integer>"));
    }
    u.push("tab bossbar send <player:player> <name:word> <length:integer>".to_owned());
    // Nametags: `<show|opaque|hide|toggle> [player] [viewer] [-s]` and the `view` variants.
    for action in ["show", "opaque", "hide", "toggle"] {
        u.push(format!("tab nametag {action}"));
        u.push(format!("tab nametag {action} -s"));
        u.push(format!("tab nametag {action} <player:player>"));
        u.push(format!("tab nametag {action} <player:player> -s"));
        u.push(format!("tab nametag {action} <player:player> <viewer:player>"));
        u.push(format!("tab nametag {action} <player:player> <viewer:player> -s"));
    }
    for action in ["showview", "opaqueview", "hideview", "toggleview"] {
        u.push(format!("tab nametag {action}"));
        u.push(format!("tab nametag {action} -s"));
        u.push(format!("tab nametag {action} <viewer:player>"));
        u.push(format!("tab nametag {action} <viewer:player> -s"));
    }
    let mut out: Vec<(String, u8)> = u.into_iter().map(|usage| (usage, 0)).collect();
    // Anything else (`/tab`, `/tab help`, unknown words) still reaches `/tab`'s own answer.
    out.push(("tab [arguments:text]".to_owned(), 0));
    out
}

/// What a command answers: lines for the sender (components) and packets.
pub struct Answer {
    pub ran: bool,
    pub lines: Vec<Value>,
    pub plain: Vec<String>,
    /// Always empty: a command's packets go out with the next tick.
    pub packets: Vec<Packet>,
}

fn answer(o: Output, minimessage: bool, pending: &mut Vec<Packet>) -> Answer {
    pending.extend(o.packets);
    let mut lines = Vec::new();
    let mut plain: Vec<String> = Vec::new();
    for (i, line) in o.replies.iter().enumerate() {
        match o.rich.iter().find(|(at, _)| *at == i) {
            Some((_, segs)) => {
                let parts: Vec<Value> = segs
                    .iter()
                    .map(|seg| match seg {
                        Seg::Fmt(t) => crate::horizon_tab::text::component(t, minimessage),
                        Seg::Lit(t, color) => serde_json::json!({ "text": t, "color": color }),
                    })
                    .collect();
                lines.push(serde_json::json!({ "text": "", "extra": parts }));
                plain.push(
                    segs.iter()
                        .map(|seg| match seg {
                            Seg::Fmt(t) => crate::horizon_tab::text::plain(t, minimessage),
                            Seg::Lit(t, _) => t.clone(),
                        })
                        .collect(),
                );
            }
            None => {
                lines.push(crate::horizon_tab::text::component(line, minimessage));
                plain.push(crate::horizon_tab::text::plain(line, minimessage));
            }
        }
    }
    Answer {
        ran: true,
        lines,
        plain,
        packets: Vec::new(),
    }
}

/// A command line (no slash) from a player (`Some((uuid, op level))`) or the console (None).
pub fn command(sender: Option<(u128, u8)>, line: &str) -> Answer {
    let none = Answer {
        ran: false,
        lines: Vec::new(),
        plain: Vec::new(),
        packets: Vec::new(),
    };
    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    let Some(s) = guard.as_mut() else { return none };
    let sender = match sender {
        Some((uuid, op_level)) => Sender::Player { uuid, op_level },
        None => Sender::Console,
    };
    let (word, rest) = match line.trim().split_once(' ') {
        Some((w, r)) => (w.to_ascii_lowercase(), r),
        None => (line.trim().to_ascii_lowercase(), ""),
    };
    let mm = s.engine.cfg.minimessage;
    let cfg = &s.engine.cfg;
    let sb = cfg
        .scoreboard
        .toggle_command
        .trim()
        .trim_start_matches('/')
        .to_ascii_lowercase();
    let bb = cfg
        .bossbar
        .toggle_command
        .trim()
        .trim_start_matches('/')
        .to_ascii_lowercase();
    let (sb_on, bb_on) = (cfg.scoreboard.enabled, cfg.bossbar.enabled);
    if word == "tab" {
        let o = commands::tab(&mut s.engine, sender, rest);
        // A reload may have switched the expansion on.
        if s.engine.cfg.register_tab_expansion {
            register_tab_expansion();
        }
        return answer(o, mm, &mut s.pending);
    }
    if sb_on && word == sb {
        let o = commands::scoreboard_toggle(&mut s.engine, sender, rest);
        return answer(o, mm, &mut s.pending);
    }
    if bb_on && word == bb {
        let o = commands::bossbar_toggle(&mut s.engine, sender, rest);
        return answer(o, mm, &mut s.pending);
    }
    none
}

/// TAB placeholders for an online player (`%player%`, `%animation:x%`, registry ones...).
pub fn parse(uuid: u128, text: &str) -> Option<String> {
    let guard = state().lock().unwrap_or_else(|e| e.into_inner());
    let s = guard.as_ref()?;
    let i = s.engine.index_of(uuid)?;
    Some(s.engine.parse_for(i, text))
}

/// At stop: what was shown goes away (players are still connected).
pub fn stop() -> Vec<Packet> {
    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    let Some(s) = guard.as_mut() else { return Vec::new() };
    s.engine.unload()
}

struct TabExpansion;

impl placeholders::Expansion for TabExpansion {
    fn identifier(&self) -> &str {
        "tab"
    }
    fn author(&self) -> &str {
        "horizon-tab"
    }
    fn request(&self, player: Option<&Player>, params: &str, _server: &Server) -> Option<String> {
        let p = player?;
        if let Some(inner) = params.strip_prefix("replace_") {
            // %tab_replace_<placeholder>%: TAB's value of %<placeholder>% for them.
            return parse_unlocked(p.uuid, &format!("%{inner}%"));
        }
        if let Some(inner) = params.strip_prefix("placeholder_") {
            return parse_unlocked(p.uuid, &format!("%{inner}%"));
        }
        tab_values()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&p.uuid)?
            .get(params)
            .cloned()
    }
}

/// `parse`, but safe to call while the state is locked (an expansion runs inside a tick): then
/// it answers None.
fn parse_unlocked(uuid: u128, text: &str) -> Option<String> {
    let guard = state().try_lock().ok()?;
    let s = guard.as_ref()?;
    let i = s.engine.index_of(uuid)?;
    Some(s.engine.parse_for(i, text))
}

fn register_tab_expansion() {
    if !placeholders::is_registered("tab") {
        placeholders::register(Box::new(TabExpansion));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn condition_permission_nodes_are_read_from_the_conditions() {
        let text = "display-condition: permission:tab.staff\n\
                    disable-condition: '!permission:tab.group.vip|%world%=x'\n\
                    other: permission:tab.staff\n\
                    text: '%permission:tab.skip%'";
        assert_eq!(permission_nodes_in(text), vec!["tab.group.vip".to_owned(), "tab.staff".to_owned()]);
        assert!(permission_nodes_in("no conditions here").is_empty());
    }

    #[test]
    fn sorting_permissions_and_uppercase_conditions_are_declared() {
        let text = "sorting-types:\n  - \"GROUPS:a,b\"\n  - \"PERMISSIONS:Tab.Sort.Admin|tab.sort.mod,tab.sort.vip\"\n  - permissions:tab.sort.low # c\n\
                    display-condition: PERMISSION:tab.vip";
        assert_eq!(
            permission_nodes_in(text),
            vec![
                "tab.sort.admin".to_owned(),
                "tab.sort.low".to_owned(),
                "tab.sort.mod".to_owned(),
                "tab.sort.vip".to_owned(),
                "tab.vip".to_owned(),
            ]
        );
    }

    #[test]
    fn files_are_read_from_the_server_plugin_folder() {
        assert_eq!(files_dir(Path::new("/srv/lobby/config")), PathBuf::from("/srv/lobby/plugins/TAB"));
    }

    #[test]
    fn start_writes_nothing_into_the_original_folder() {
        let root = std::env::temp_dir().join(format!("horizon-tab-start-{}", std::process::id()));
        let config = root.join("config");
        let plugin = root.join("plugins").join("TAB");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(plugin.join("config.yml"), "debug: false\n").unwrap();
        let log = start(&config);
        // Only the file that exists is there; the missing ones are reported, not written.
        let mut names: Vec<String> = std::fs::read_dir(&plugin)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["config.yml".to_owned()]);
        assert!(log.iter().any(|l| l.contains("groups.yml missing")));
        assert_eq!(std::fs::read_to_string(plugin.join("config.yml")).unwrap(), "debug: false\n");
        assert!(!config.join("tab").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod player_name_completion_tests {
    use super::player_name_expected;

    fn usages() -> Vec<String> {
        [
            "tab reload",
            "tab dump <player:player>",
            "tab player <name:player_name>",
            "tab player <name:player_name> remove",
            "tab player <name:player_name> tabprefix [value:text]",
            "tab group <name:word>",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect()
    }

    #[test]
    fn name_slot_after_a_literal_word() {
        assert!(player_name_expected(&usages(), "tab", &["player", ""]));
        assert!(player_name_expected(&usages(), "tab", &["player", "Ste"]));
    }

    #[test]
    fn no_name_slot_for_other_words_or_roots() {
        assert!(!player_name_expected(&usages(), "tab", &["group", ""]));
        assert!(!player_name_expected(&usages(), "tab", &["dump", ""]));
        assert!(!player_name_expected(&usages(), "tab", &["player", "Steve", ""]));
        assert!(!player_name_expected(&usages(), "bossbar", &["player", ""]));
        assert!(!player_name_expected(&usages(), "tab", &[""]));
        assert!(!player_name_expected(&usages(), "tab", &[]));
    }
}
