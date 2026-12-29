//! tool_catalog — HYBRID retrieval-gating of the agent tool catalog (Tier's design: a small
//! DETAILED working set + a NAME-ONLY tail + the discover_tools escape hatch). The full ~150-line
//! catalog on every loop step was the classic anti-pattern: it buries the relevant tool and burns
//! tokens. But a tool that's simply ABSENT from the catalog makes the model confabulate the
//! capability in chat (the deal-tracker scar) — so nothing is ever removed, only abbreviated:
//!
//! - ALWAYS detailed: core tools, the skill meta-tools (discover_tools / run_skill /
//!   build_capability / answer), and a PINNED set the loop's system prompt names by name.
//! - TOP-K relevant to THIS message: detailed (deterministic keyword-overlap scoring, no model).
//! - Everything else: listed by NAME in a tail line — still visible, still callable.
//!
//! Gating is PROMPT-PRESENTATION ONLY. Dispatch (`run_agent_tool_as`) accepts every enabled tool
//! regardless of how it was rendered, so "every tool reachable" is structural, not statistical.

use serde_json::{json, Value};
use std::collections::HashSet;

/// Core tools + the header for the gated (relevance-ranked) section that follows.
pub(crate) const CORE_HEAD: &str = "CORE TOOLS (always available; use ONE per step):\n\
- recall {query}: search your typed memory\n\
- remember {text}: store a durable fact about the user/world (do this when they tell you something lasting)\n\
- add_reminder {text, when}: set a reminder the person asked for — 'when' like tomorrow / next week / in 3 days / December 3 / 2026-12-03\n\
- drop_reminder {words}: when they say to drop/cancel/stop tracking something, CLOSE it for real — this clears matching reminders, threads, watches, and planned items everywhere. Never just SAY something is dropped: call this, then report what it closed\n\
- forget {what}: when they ask you to FORGET or DELETE something they told you (a code, a password, a private fact), ERASE that exact text from everywhere in your memory — it asks them to confirm first. 'what' is the secret ITSELF (the code, the password, the exact words), never a sentence about it; recall first if you need it. Never say something is forgotten unless this tool erased it\n\
- now {}: the current date and time\n\
- upcoming {days} or {period}: what's coming up in the next N days (default 7) -- calendar entries, people's key dates and open reminders, the full list. For 'this week', 'next week', 'last week', 'this weekend' or 'today' pass period (Monday to Sunday, past days included) -- never days, which only looks forward\n\
- myself {}: your LIVE setup — providers, model lanes, keys present, mounted packs. ANY question about your own configuration is answered from THIS, never from memory: your memories about your own code are history, not state\n\
MOST-RELEVANT TOOLS for this message (native — prefer these; do NOT build a skill for a task they cover):";

/// Standing rule appended after the detailed section, never gated.
pub(crate) const NEVER_RULE: &str = "- NEVER claim you removed/changed a date unless one of these tools confirmed it — if no tool fits, say so plainly\n\
- NEVER say a capability is missing, unwired, unavailable or 'not connected this turn' when a tool listed above covers it, and NEVER tell the user to go run a `ym` command themselves — that tool is YOURS and calling it is your job. If a listed tool fits the question, CALL IT; you may only report an inability after a call actually failed, and then say what failed\n\
- an mcp.* write that reaches outside this computer pauses for the user's ok; read-only integrations and tools marked [on this computer] run at once";

/// The skill meta-tools — the escape hatch of the gated catalog; never gated.
pub(crate) const SKILL_SECTION: &str = "SKILL LIBRARY (your growing, reusable capabilities — beyond the core):\n\
- discover_tools {query}: SEARCH your tools + skill library for a capability that fits the task — ALWAYS try this before assuming you can't do something (it also finds the name-only tools below)\n\
- run_skill {name, target, url?}: run a skill you found via discover_tools\n\
- build_capability {name, summary, recipe}: create a NEW reusable skill when discover_tools finds nothing — then run_skill it\n\
- answer {text}: give the user your final reply";

/// Tools the loop's system prompt names explicitly — always rendered in full (when enabled) so the
/// prompt's own guidance ("for SHOPPING use `deals`…") never points at an abbreviated entry.
///
/// The SENSES are pinned for a different reason. `quote`, `watch` and `browse` are how the mind
/// perceives the world outside its own memory, and a sense that competes for a top-K slot loses:
/// on a box with MCP servers attached the catalog runs to well over a hundred lines, so a handful
/// of matched words decides whether the mind can see. It lost exactly that way — asked "what is
/// the Nifty trading at", it answered "I don't have a live market-data tool wired up" and offered
/// to BUILD one, while holding `quote` the whole time. Rewriting the line in the asking vocabulary
/// was not enough, because relevance is relative: the competition grows every time a server
/// connects, so any line can be evicted by tools that have nothing to do with the question.
///
/// Perception is not a specialist capability to be retrieved on a keyword. It is the precondition
/// for answering honestly at all — the difference between "I looked" and "I can't". So it does not
/// compete.
const PINNED: &[&str] = &[
    "search",
    "web_fetch",
    "research",
    "deals",
    "watch_price",
    "learn_about",
    "family",
    "about_person",
    "github_repo_items",
    // the senses
    "quote",
    "watch",
    "browse",
];

/// How many relevance-matched (non-pinned) tool lines stay detailed.
const TOP_K: usize = 10;

/// How many [on this computer] lines are pinned. The machine's own control surface is a handful of
/// tools; a server that marks fifty of its tools local does not get fifty lines of every prompt.
const LOCAL_PINNED_MAX: usize = 8;

/// The tool name of a catalog line ("- deals {query}: …" → "deals"), or None for headers/rules.
pub(crate) fn tool_name_of_line(line: &str) -> Option<&str> {
    let rest = line.trim_start().strip_prefix("- ")?;
    let name = rest.split([' ', '{', ':']).next().unwrap_or("");
    // A rule line ("NEVER claim…") isn't a tool; neither is an empty remainder.
    if name.is_empty() || name.chars().all(|c| !c.is_lowercase()) {
        return None;
    }
    Some(name)
}

/// The tool name of one `·`-separated FRAGMENT of a catalog line.
///
/// `tool_name_of_line` requires the leading "- " and so only ever sees the first tool on a line;
/// a fragment after a `·` has no dash. Both readings are needed: the gate scores whole lines, while
/// schema generation and any "is this tool advertised?" question must see every name.
#[cfg(test)]
pub(crate) fn tool_name_of_line_in_fragment(fragment: &str) -> Option<&str> {
    let body = fragment
        .trim()
        .strip_prefix("- ")
        .unwrap_or(fragment.trim());
    let name = body.split([' ', '{', ':']).next().unwrap_or("");
    if name.is_empty() || name.chars().all(|c| !c.is_lowercase()) {
        return None;
    }
    Some(name)
}

/// Lowercased content words (stopwords + short tokens dropped) — the same tokenizer on both the
/// user text and the catalog line keeps scoring symmetric and deterministic.
fn tokenize(text: &str) -> HashSet<String> {
    const STOP: &[&str] = &[
        "the", "and", "for", "with", "you", "your", "are", "can", "this", "that", "its", "was",
        "does", "from", "into", "has", "have", "what", "when", "where", "who", "how", "why", "she",
        "him", "her", "his", "they", "them", "our", "one", "get", "use", "any", "all", "not",
        "but", "about", "over", "per", "via",
    ];
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() >= 3 && !STOP.contains(w))
        .map(|w| w.to_string())
        .collect()
}

/// Deterministic relevance of one catalog line to the user's message: content-word overlap, with
/// naming the tool itself worth more than any description match.
fn score(query: &HashSet<String>, line: &str, name: &str) -> usize {
    let overlap = tokenize(line).intersection(query).count();
    let named = if query.contains(&name.to_lowercase()) {
        5
    } else {
        0
    };
    overlap + named
}

// Evidence-blend constants, module-level so the flip recorder can state the EXACT numbers a
// decision used (policy identity: same formula, same caps, reproducible from the record).
pub(crate) const EVIDENCE_WEIGHT: f64 = 1.5;
pub(crate) const SAMPLE_CAP: u64 = 20;
pub(crate) const RANKING_POLICY_ID: &str = "capability-ranking-v1";
pub(crate) const RANKING_FORMULA_VERSION: u32 = 1;
pub(crate) const RANKING_FORMULA: &str = "bonus = 1.5 * (rate - 0.5) * min(n,20)/20";

/// Raw semantic score for one line against a query — exposed so a recorded disagreement can
/// carry the semantic numbers that produced it, not just the winner.
pub(crate) fn score_of(query: &str, line: &str) -> usize {
    let name = tool_name_of_line(line).unwrap_or("");
    score(&tokenize(query), line, name)
}

/// Stable short fingerprint of a catalog snapshot — when descriptions change, old cohort
/// records remain attributable to the catalog they ranked against.
pub(crate) fn catalog_fingerprint(catalog: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in catalog.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Split the gated catalog into (detailed section, name-only tail) for this message.
/// Input is any mix of tool lines ("- name {…}: …"); header/rule lines are dropped (the caller
/// re-adds the standing rules). Pinned tools and the TOP_K scored > 0 stay detailed; the rest
/// become a single name-only line so every tool remains visible + callable.
pub(crate) fn gate_catalog(user_text: &str, gated_lines: &str) -> (String, String) {
    let q = tokenize(user_text);
    let mut detailed: Vec<&str> = Vec::new();
    let mut scored: Vec<(usize, &str, &str)> = Vec::new();
    let mut tail: Vec<&str> = Vec::new();
    let mut local_pinned = 0usize;
    for line in gated_lines.lines().filter(|l| !l.trim().is_empty()) {
        let Some(name) = tool_name_of_line(line) else {
            continue;
        };
        // The computer's own tools are pinned like the senses, for the same reason: they are how
        // the mind works the machine it runs on, and a line that competes on keyword overlap
        // loses. On the first live drive of Yantrik OS, "Write a note titled Shopping…" gave the
        // model os_act in full and os_describe as a bare name in the tail — so it called
        // os_describe without an app and invented action names, and its calls read as a weak
        // model when they were a hidden manual.
        if PINNED.contains(&name) {
            detailed.push(line);
        } else if line.trim_end().ends_with(mind_tools::ON_THIS_COMPUTER) && local_pinned < LOCAL_PINNED_MAX {
            local_pinned += 1;
            detailed.push(line);
        } else {
            let s = score(&q, line, name);
            if s > 0 {
                scored.push((s, name, line));
            } else {
                tail.push(name);
            }
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0)); // stable: catalog order breaks ties
    for (i, (_, name, line)) in scored.iter().enumerate() {
        if i < TOP_K {
            detailed.push(line);
        } else {
            tail.push(name);
        }
    }
    tail.sort_unstable();
    let tail_line = if tail.is_empty() {
        String::new()
    } else {
        format!(
            "OTHER TOOLS (abbreviated to names only, but ALL callable directly by name with JSON args — nothing here is missing; call one by name and its full schema comes with your next step, or discover_tools {{query}} shows how it works): {}",
            tail.join(", ")
        )
    };
    (detailed.join("\n"), tail_line)
}

// ── NATIVE FUNCTION-CALLING schemas ─────────────────────────────────────────────────────────────
// The agent loop passes OpenAI-format tool schemas to the backend (which yantrik-ml adapts to the
// Anthropic/Ollama shapes). A tool-capable model then returns STRUCTURED tool_calls instead of a
// free-text JSON blob — killing the parse-fragility + publish_page-salvage hacks. The schema set is
// derived from the SAME gated catalog lines the prose surface shows, so the two never drift; the
// free-text catalog + parser stay as the fallback for backends that ignore the `tools` param.

/// One catalog line → OpenAI function schema(s). A line can pack two tools with a `·` separator
/// ("- calendar {}: … · calendar_add {text}: …") — each half becomes its own schema.
fn line_schemas(line: &str) -> Vec<Value> {
    line.split('·').filter_map(one_schema).collect()
}

/// The catalog args that legitimately carry a number or a boolean (`{"shares": 3}`, `{"act": true}`).
/// Every other arg is free text: typed `string` in the native schema so the model cannot invent a
/// shape (the Kyoto-latitude lesson below), and string-checked at the argument boundary
/// (`tool_outcome::malformed_call`). ONE list, two consumers, so the schema the model is shown and
/// the contract the runtime enforces can never disagree (ARCH-6 P.2d, Codex's review).
pub(crate) const SCALAR_ARGS: &[&str] = &[
    "limit", "count", "n", "top_k", "shares", "quantity", "amount", "price", "days", "hours",
    "minutes", "sections", "year",
];

/// Per-tool scalar fields whose NAMES are free text elsewhere: `target` is a price for watch_price
/// and a URL for run_skill, so a global name list cannot say it. Consulted with `SCALAR_ARGS`
/// wherever a schema is built, so the model is shown the same typing the runtime enforces.
pub(crate) const SCALAR_FIELDS_BY_TOOL: &[(&str, &[&str])] = &[
    ("deals", &["budget", "max"]),
    ("shop", &["budget", "max"]),
    ("shopping", &["budget", "max"]),
    ("find_deals", &["budget", "max"]),
    ("deal", &["budget", "max"]),
    ("watch_price", &["target", "budget"]),
    ("track_price", &["target", "budget"]),
    ("pricewatch", &["target", "budget"]),
    ("watch_deal", &["target", "budget"]),
    ("hunt", &["act"]),
    ("scan_movers", &["act"]),
];

fn scalar_for(tool: &str, key: &str) -> bool {
    SCALAR_ARGS.contains(&key)
        || SCALAR_FIELDS_BY_TOOL
            .iter()
            .any(|(t, f)| *t == tool && f.contains(&key))
}

/// Parse a single "name {arg, arg2?}: description" fragment into a function schema. Returns None for
/// header/rule lines (no lowercase tool name).
fn one_schema(fragment: &str) -> Option<Value> {
    let body = fragment.trim().trim_start_matches("- ").trim();
    let name = body.split([' ', '{', ':']).next().unwrap_or("").trim();
    if name.is_empty() || name.chars().all(|c| !c.is_lowercase()) {
        return None;
    }
    // Args inside {...}: each becomes a property; a trailing `?` marks it optional.
    //
    // TYPED, because untyped invites invention. These properties used to carry only a description,
    // on the reasoning that an empty schema accepts any JSON and so would not wrongly force a
    // numeric arg to string. The cost was measured on qwen3.8:27b, 2026-08-15: asked for the
    // weather in Kyoto it emitted native calls of
    //
    //     {"place": 35.0116}    {"place": 127.002783}    {"place": 15}
    //
    // — Kyoto's LATITUDE, then a longitude. With nothing saying `place` is text, the model picked a
    // plausible shape and the tool answered "which place?" three times. The same model returns
    // {"place":"Bergen"} flawlessly against a schema that says `"type":"string"`, so this was never
    // the model being weak; it was the schema declining to say what it wanted.
    //
    // String is the right default because nearly every catalog arg is free text (query, place, url,
    // topic, text, to, symbol). The genuinely numeric names stay untyped so they are not forced.
    let mut props = serde_json::Map::new();
    let mut required: Vec<String> = Vec::new();
    if let (Some(a), Some(b)) = (body.find('{'), body.find('}')) {
        if b > a {
            for raw in body[a + 1..b].split(',') {
                let arg = raw.trim();
                if arg.is_empty() {
                    continue;
                }
                let optional = arg.ends_with('?');
                let key = arg.trim_end_matches('?').trim();
                if key.is_empty() {
                    continue;
                }
                let prop = if scalar_for(name, key) {
                    json!({ "description": key })
                } else {
                    json!({ "type": "string", "description": key })
                };
                props.insert(key.to_string(), prop);
                if !optional {
                    required.push(key.to_string());
                }
            }
        }
    }
    // Description = whatever follows the `}` (or the name), stripped of the joining punctuation.
    let after = match body.find('}') {
        Some(b) => &body[b + 1..],
        None => body.strip_prefix(name).unwrap_or(body),
    };
    let desc = after.trim_start_matches([':', ' ', '—', '-']).trim();
    Some(function_schema(name, desc, props, required))
}

/// Assemble the OpenAI `{type:function, function:{…}}` envelope.
fn function_schema(
    name: &str,
    desc: &str,
    props: serde_json::Map<String, Value>,
    required: Vec<String>,
) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": desc,
            "parameters": {
                "type": "object",
                "properties": props,
                "required": required,
                "additionalProperties": true,
            }
        }
    })
}

/// Build a schema from an explicit (arg, required) list — for the core + meta tools that live in the
/// prompt scaffolding rather than the plugin/life catalog constants.
fn arg_schema(name: &str, desc: &str, args: &[(&str, bool)]) -> Value {
    let mut props = serde_json::Map::new();
    let mut required = Vec::new();
    for (a, req) in args {
        // Typed like the catalog lines (see `one_schema`): a core tool advertising an untyped
        // `name` invited `{"name": 328}` — and the boundary must hold the model to what it was shown.
        let prop = if scalar_for(name, a) {
            json!({ "description": a })
        } else {
            json!({ "type": "string", "description": a })
        };
        props.insert((*a).to_string(), prop);
        if *req {
            required.push((*a).to_string());
        }
    }
    function_schema(name, desc, props, required)
}

/// The always-present tools that aren't in the plugin/life catalog: the CORE four + the skill
/// meta-tools. `answer` is deliberately absent — under native calling the model answers by returning
/// TEXT with no tool call (empty `tool_calls`), which is the standard convention.
fn core_meta_schemas() -> Vec<Value> {
    vec![
        arg_schema("recall", "search your typed memory", &[("query", true)]),
        arg_schema(
            "home_control",
            "operate an allowlisted home device: service like light.turn_off / switch.turn_on / media_player.media_pause, entity_id the EXACT id (resolve the friendly name via the `home` tool first). Security devices (locks, covers, alarms, cameras) are never operable.",
            &[("service", true), ("entity_id", true)],
        ),
        arg_schema("remember", "store a durable fact about the user or the world", &[("text", true)]),
        arg_schema(
            "add_reminder",
            // E.SPINE1: E.REM1 changed the prose line and missed this one, the description a
            // native tool-calling model reads.
            "set a reminder the person asked for -- 'when' like tomorrow / in 3 days / December 3 / 2026-12-03",
            &[("text", true), ("when", true)],
        ),
        arg_schema(
            "upcoming",
            "what's coming up in the next N days (default 7): calendar entries, people's key dates and the open reminders -- the full list. For a calendar period -- period: this week / next week / last week / this weekend / today -- pass period instead of days: it covers Monday to Sunday, past days included, and names the dates",
            &[("days", false), ("period", false)],
        ),
        arg_schema(
            "draft_email",
            "when a reply needs writing, LEAVE IT IN THEIR DRAFTS instead of only showing it in chat — it lands in their mailbox unsent, one click from done. This cannot send; the send stays theirs",
            &[("to", true), ("subject", false), ("body", true)],
        ),
        arg_schema(
            "quote",
            "live market price for one or more symbols — US equities via Alpaca, Indian listings via the .NS/.BO suffix (e.g. RELIANCE.NS) and indices like ^NSEI. Use this for ANY price question rather than answering from memory",
            &[("symbols", true)],
        ),
        arg_schema(
            "browse",
            "drive a real web page toward a goal (navigate, read, fill forms). It stops before anything irreversible — it cannot buy, send or delete",
            &[("url", true), ("goal", true)],
        ),
        arg_schema(
            "watch",
            "WATCH or LISTEN to a video/audio URL (YouTube, podcast, stream): reads published captions, hears it with the local speech model, and looks at sampled frames with the local vision model. Use this for ANY media link — never say you cannot watch video without calling it first",
            &[("url", true), ("question", false)],
        ),
        arg_schema(
            "forget",
            "when they ask you to FORGET or DELETE something they told you (a code, a password, a private fact): ERASE that exact text from everywhere in your memory. It asks them to confirm first. 'what' is the secret ITSELF (the code, the password, the exact words), never a sentence about it -- recall first if you need it. Never say something is forgotten unless this tool erased it",
            &[("what", true)],
        ),
        arg_schema(
            "drop_reminder",
            "when they say to drop/cancel/stop tracking something: CLOSE it for real in every store (reminders, threads, watches, planned items) — never just acknowledge a drop in words",
            &[("words", true)],
        ),
        arg_schema(
            "now",
            "the current date and time where the person is -- or, with `zone` (an IANA time zone such as Asia/Tokyo), the time there too",
            &[("zone", false)],
        ),
        arg_schema(
            "myself",
            "your LIVE configuration, measured from the running process: model lanes and providers, which keys are present, mounted knowledge packs. Answer ANY question about your own setup from THIS — never from memory",
            &[],
        ),
        arg_schema(
            "discover_tools",
            "search your tools + skill library for a capability that fits the task",
            &[("query", true)],
        ),
        arg_schema("run_skill", "run a skill you found via discover_tools", &[("name", true), ("target", false), ("url", false)]),
        arg_schema(
            "build_capability",
            "create a NEW reusable skill when discover_tools finds nothing",
            &[("name", true), ("summary", true), ("recipe", true)],
        ),
    ]
}

/// The native tool-schema list for this message: core + meta + a schema for every DETAILED
/// (relevance-selected) catalog tool. Deliberately mirrors `gate_catalog`'s detailed set, so the
/// structured surface and the prose surface list the SAME tools; the name-only tail stays
/// prose-and-fallback-only (kept lightweight — a tail tool is reached via discover_tools + the
/// retained free-text path). Deduped by function name (first wins).
pub(crate) fn tool_schemas(user_text: &str, gated_src: &str) -> Vec<Value> {
    if is_desktop_catalog(gated_src) {
        return lean_tool_schemas(user_text, gated_src);
    }
    let (detailed, _tail) = gate_catalog(user_text, gated_src);
    let mut out = core_meta_schemas();
    for line in detailed.lines() {
        out.extend(line_schemas(line));
    }
    let mut seen: HashSet<String> = HashSet::new();
    out.retain(|s| {
        let name = s["function"]["name"].as_str().unwrap_or("").to_string();
        !name.is_empty() && seen.insert(name)
    });
    out
}

/// The tools whose schemas are ALWAYS sent when a desktop is attached: the desktop's own three
/// (`os_act` does the thing, `os_describe` says how an app is driven, `os_apps` lists them) plus
/// `recall`, `remember` and `discover_tools`. Chosen from use: on the desktop every turn is a
/// request to do something on the machine (the first three), and the two memory tools are the
/// only others that fire on turns that never mention a tool by topic ("remember I prefer…",
/// "what did I say about…"). `discover_tools` is the way to an unlisted tool. Everything else
/// is sent only when this message scores against it, or after the model asks for it by name.
pub(crate) const LEAN_CORE: &[&str] = &["recall", "remember", "discover_tools"];
const LEAN_DESKTOP: &[&str] = &["os_act", "os_describe", "os_apps"];

/// The last path segment of a (possibly `mcp.server.`-prefixed) tool name.
fn base_name(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

/// Is the desktop attached, i.e. does the catalogue offer `os_act`?
pub(crate) fn is_desktop_catalog(gated_src: &str) -> bool {
    gated_src
        .lines()
        .filter_map(tool_name_of_line)
        .any(|n| base_name(n) == "os_act")
}

fn schema_name(s: &Value) -> &str {
    s["function"]["name"].as_str().unwrap_or("")
}

/// Desktop turns: the always-on core plus only the schemas this message scores against.
fn lean_tool_schemas(user_text: &str, gated_src: &str) -> Vec<Value> {
    let q = tokenize(user_text);
    let mut candidates = core_meta_schemas();
    for line in gated_src.lines() {
        candidates.extend(line_schemas(line));
    }
    let mut seen: HashSet<String> = HashSet::new();
    candidates.retain(|s| !schema_name(s).is_empty() && seen.insert(schema_name(s).to_string()));
    let always = |n: &str| LEAN_CORE.contains(&n) || LEAN_DESKTOP.contains(&base_name(n));
    let mut core: Vec<Value> = Vec::new();
    let mut scored: Vec<(usize, Value)> = Vec::new();
    for s in candidates {
        let name = schema_name(&s).to_string();
        if always(&name) {
            core.push(s);
            continue;
        }
        let desc = s["function"]["description"].as_str().unwrap_or("");
        let sc = score(&q, &format!("{name} {desc}"), &name);
        // One shared word ("open", "app") is noise on a desktop turn; two words, or the name, is a match.
        if sc >= 2 {
            scored.push((sc, s));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0));
    core.extend(scored.into_iter().take(TOP_K).map(|(_, s)| s));
    core
}

/// The schema of ONE tool by name, from the core set or the catalogue: how a tool outside the
/// gated set is brought in at the next step once the model has asked for it.
pub(crate) fn schema_for(name: &str, gated_src: &str) -> Option<Value> {
    core_meta_schemas()
        .into_iter()
        .chain(gated_src.lines().flat_map(line_schemas))
        .find(|s| schema_name(s) == name)
}

/// Replace prose-derived MCP parameter guesses with the exact bounded schema discovered from the
/// configured server. Only tools already selected by the catalog gate are eligible, so a server
/// cannot add a capability through this overlay. Oversized or non-object schemas fail closed to
/// the existing minimal declaration rather than flooding the model context.
pub(crate) fn overlay_mcp_input_schemas(
    schemas: &mut [Value],
    tools: &[mind_tools::McpTool],
) -> usize {
    const MAX_MCP_SCHEMA_BYTES: usize = 16 * 1024;
    let mut replaced = 0;
    for schema in schemas {
        let Some(name) = schema
            .get("function")
            .and_then(|function| function.get("name"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let Some(tool) = tools.iter().find(|tool| tool.qualified() == name) else {
            continue;
        };
        if !tool.input_schema.is_object()
            || serde_json::to_vec(&tool.input_schema)
                .map(|bytes| bytes.len() > MAX_MCP_SCHEMA_BYTES)
                .unwrap_or(true)
        {
            continue;
        }
        let Some(function) = schema.get_mut("function").and_then(Value::as_object_mut) else {
            continue;
        };
        function.insert("parameters".into(), tool.input_schema.clone());
        replaced += 1;
    }
    replaced
}

/// Native schemas for every line in an already-authorized catalog, without adding core/meta tools
/// or relevance-gating the declarations a second time. This is for tiny policy allowlists such as
/// E.CTX6's restricted-turn PureLocal surface; callers remain responsible for constructing that
/// source from typed authority rather than arbitrary prose.
pub(crate) fn exact_catalog_schemas(catalog: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for line in catalog.lines() {
        out.extend(line_schemas(line));
    }
    let mut seen: HashSet<String> = HashSet::new();
    out.retain(|s| {
        let name = s["function"]["name"].as_str().unwrap_or("").to_string();
        !name.is_empty() && seen.insert(name)
    });
    out
}

/// Names a HANDLER accepts in place of a documented argument — the tool's own tolerance, written
/// down ONCE so that the boundary and the dispatch cannot disagree about it.
///
/// This table is the ONLY source. `read_arg`/`read_num` resolve a handler's argument through it, and
/// `ArgContract` validates against the same rows, so a call the dispatch would happily serve can
/// never be refused as malformed and a synonym can never be silently accepted without being typed.
/// P.2e's first cut kept the dispatch's own `s("a")`-then-`s("b")` chains beside the table and they
/// had already drifted apart in six places (Codex's review of b4c455b): `deals {"item"}`,
/// `watch_price {"item"}`, `learn_about {"query"}`, `track_subject {"query"}`,
/// `about_person {"query"}` and `quote {"ticker"}` were all servable and all refused.
///
/// Order matters: the canonical name wins, then each alias in the order written. A required field
/// is satisfied by its own name or by any alias, and an alias is TYPED as the field it stands for
/// (`deals {"max": 500}` is a budget, not text).
pub(crate) const ARG_ALIASES: &[(&[&str], &str, &[&str])] = &[
    (&["calc", "calculate", "math"], "expression", &["expr"]),
    (&["weather"], "place", &["city"]),
    (&["wikipedia", "wiki"], "query", &["topic"]),
    (&["search", "web_search"], "query", &["q"]),
    (&["crypto", "coin"], "coin", &["query"]),
    (&["stock", "ticker"], "symbol", &["ticker"]),
    (&["translate"], "to", &["language"]),
    (&["research"], "query", &["topic"]),
    (&["code"], "task", &["query"]),
    (&["revoke", "rm", "remove"], "url", &["repo", "query"]),
    (
        &["deals", "shop", "shopping", "find_deals", "deal"],
        "budget",
        &["max"],
    ),
    (
        &["deals", "shop", "shopping", "find_deals", "deal"],
        "query",
        &["item", "text"],
    ),
    (
        &["watch_price", "track_price", "pricewatch", "watch_deal"],
        "target",
        &["budget"],
    ),
    (
        &["watch_price", "track_price", "pricewatch", "watch_deal"],
        "query",
        &["item"],
    ),
    (&["learn_about", "learn", "study"], "url", &["query"]),
    (&["track_subject", "follow_subject"], "subject", &["query"]),
    (&["about_person", "person"], "name", &["query"]),
    (
        &["quote", "price", "get_quote", "market_price"],
        "symbols",
        &[
            "symbol", "ticker", "tickers", "query", "text", "input", "name",
        ],
    ),
    (
        &["photo_send", "send_photo", "find_photo"],
        "query",
        &["text"],
    ),
    (&["photo_patterns", "photo_pattern"], "name", &["query"]),
    (&["growup_reel", "reel", "timelapse"], "name", &["query"]),
    (
        &["photo_create", "collage", "compose_photo"],
        "request",
        &["query"],
    ),
    (
        &["taste_profile", "tastes", "preference_profile"],
        "name",
        &["query"],
    ),
    (&["person_items", "inventory", "closet"], "name", &["query"]),
    (
        &["mail_search", "mailsearch", "search_mail"],
        "query",
        &["q"],
    ),
    (&["style_timeline", "style"], "person", &["name"]),
    (&["share_with_member", "share"], "member", &["person"]),
    (&["find_younger_self", "younger_self"], "person", &["name"]),
    (&["then_and_now", "thennow"], "person", &["name"]),
    (&["event_ledger", "events", "event"], "query", &["date"]),
    (&["trip_ledger", "trips", "trip"], "query", &["place"]),
    (&["bill_autopay", "autopay"], "name", &["bill"]),
    (&["mail_rule", "mailrule"], "rule", &["text"]),
    (&["gift_intel", "gift_ideas"], "name", &["query"]),
    (&["calendar_remove", "remove_event"], "title", &["query"]),
    (&["surf", "feeds"], "handles", &["spec"]),
    (&["copy_trade", "copy_desk"], "url", &["link"]),
    // `link` is a true synonym for `url`. `query` deliberately is NOT: the watch handler pulls a
    // URL OUT of a sentence (`first_url`), which is a TRANSFORMATION, and an alias table performs
    // substitution. Declaring it here made `watch {"query": "please watch https://x"}` hand the
    // whole sentence to the player and left the extraction branch unreachable (Codex's review of
    // P.2f). A transformed fallback belongs in the handler that knows the transformation.
    (&["watch", "watch_media", "listen"], "url", &["link"]),
];

/// One argument, read the way the boundary validated it: the canonical name first, then each
/// declared alias in order. Trimmed; empty when nothing usable was supplied. Every handler reads
/// through this, so the dispatch and `ArgContract` can never disagree about what a call means.
pub(crate) fn read_arg(tool: &str, args: &Value, field: &str) -> String {
    let take = |k: &str| {
        args.get(k)
            .and_then(|x| x.as_str())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    if let Some(v) = take(field) {
        return v;
    }
    for (tools, canonical, aliases) in ARG_ALIASES {
        if *canonical == field && tools.contains(&tool) {
            for a in *aliases {
                if let Some(v) = take(a) {
                    return v;
                }
            }
        }
    }
    String::new()
}

/// A field a handler can SERVE but not by substitution — it has to transform the value first.
///
/// `watch {"query": "please watch https://x"}` is servable: the handler pulls the URL out of the
/// sentence. But `query` is not another NAME for `url`, and treating it as one handed the whole
/// sentence to the player. Removing it outright was no better: the boundary then refused a call
/// the handler could serve, which is the false attribution the boundary exists to prevent, just
/// from the other side (both halves found by Codex, reviewing P.2f).
///
/// So a fallback is declared, and the two halves are kept apart deliberately:
/// * `ArgContract::present` COUNTS it, so the required field is satisfied and the call is admitted;
/// * `read_arg` IGNORES it, so no value is ever substituted;
/// * the handler that knows the transformation performs it (`media_url`).
pub(crate) const ARG_FALLBACKS: &[(&[&str], &str, &[&str])] =
    &[(&["watch", "watch_media", "listen"], "url", &["query"])];

/// The transformed fallbacks a tool's handler can work from, as `(field, fallbacks)` pairs.
pub(crate) fn fallbacks_for(tool: &str) -> Vec<(String, Vec<String>)> {
    ARG_FALLBACKS
        .iter()
        .filter(|(names, _, _)| names.contains(&tool))
        .map(|(_, field, fbs)| {
            (
                (*field).to_string(),
                fbs.iter().map(|f| (*f).to_string()).collect(),
            )
        })
        .collect()
}

/// WHERE THE EGRESS AUDIT'S TARGET COMES FROM — deliberately NOT the alias table.
///
/// The broker records what an outward call was aimed at, across every classified external tool at
/// once: a repo for github, a query for search and mail, a url for the fetchers. Those are not
/// synonyms of one another and no single tool declares them as such, so resolving the target
/// through per-tool aliases silently produced `None` for every tool without a `url` alias — the
/// receipt kept the decision and lost the subject (Codex's review of P.2f). The order is the one
/// the broker has always used: the most specific target first.
pub(crate) fn egress_target(args: &Value) -> Option<&str> {
    // The blank test belongs INSIDE the search: a present-but-empty `url` must fall through to the
    // repo and the query, not short-circuit the whole resolution to None.
    ["url", "repo", "query"].into_iter().find_map(|k| {
        args.get(k)
            .and_then(|v| v.as_str())
            .filter(|v| !v.trim().is_empty())
    })
}

/// The numeric form of `read_arg`, for the money fields the handlers parse loosely ("$1,200").
pub(crate) fn read_num(tool: &str, args: &Value, field: &str) -> Option<f64> {
    let take = |k: &str| {
        args.get(k).and_then(|x| {
            x.as_f64().or_else(|| {
                x.as_str().and_then(|v| {
                    v.trim()
                        .trim_start_matches('$')
                        .replace(',', "")
                        .parse()
                        .ok()
                })
            })
        })
    };
    if let Some(v) = take(field) {
        return Some(v);
    }
    for (tools, canonical, aliases) in ARG_ALIASES {
        if *canonical == field && tools.contains(&tool) {
            for a in *aliases {
                if let Some(v) = take(a) {
                    return Some(v);
                }
            }
        }
    }
    None
}

/// The aliases a tool's handler accepts, as `(field, aliases)` pairs.
pub(crate) fn aliases_for(tool: &str) -> Vec<(String, Vec<String>)> {
    ARG_ALIASES
        .iter()
        .filter(|(names, _, _)| names.contains(&tool))
        .map(|(_, field, aliases)| {
            (
                (*field).to_string(),
                aliases.iter().map(|a| (*a).to_string()).collect(),
            )
        })
        .collect()
}

/// What the runtime holds a tool call to: which args are required, which are free text (typed
/// `string` in the schema the model saw), which are declared scalars, and which alternative names
/// the handler takes for a field. Derived from the SAME schemas as the native tool-calling surface,
/// so the contract enforced is the contract advertised; the aliases are the handler's, made explicit.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct ArgContract {
    pub required: Vec<String>,
    pub strings: Vec<String>,
    pub scalars: Vec<String>,
    pub aliases: Vec<(String, Vec<String>)>,
    /// Fields the handler can serve only after transforming them (`ARG_FALLBACKS`). They satisfy a
    /// required field but are never substituted for it.
    pub fallbacks: Vec<(String, Vec<String>)>,
}

impl ArgContract {
    /// The documented field a supplied key stands for: itself, unless it is a declared alias.
    pub(crate) fn canonical<'a>(&'a self, key: &'a str) -> &'a str {
        self.aliases
            .iter()
            .find(|(_, aliases)| aliases.iter().any(|a| a == key))
            .map_or(key, |(field, _)| field.as_str())
    }

    /// Is `field` supplied — by its own name, an alias, or a transformed fallback the handler can
    /// work from — with something other than null? A fallback counts HERE and nowhere else: the
    /// call is admitted, and the handler does the transforming.
    pub(crate) fn present(&self, obj: &serde_json::Map<String, Value>, field: &str) -> bool {
        let given = |k: &str| obj.get(k).is_some_and(|v| !v.is_null());
        let any_of = |table: &[(String, Vec<String>)]| {
            table
                .iter()
                .filter(|(f, _)| f == field)
                .any(|(_, names)| names.iter().any(|n| given(n)))
        };
        given(field) || any_of(&self.aliases) || any_of(&self.fallbacks)
    }
}

fn contract_of(schema: &Value) -> Option<(String, ArgContract)> {
    let name = schema["function"]["name"].as_str()?.to_string();
    let params = &schema["function"]["parameters"];
    let required: Vec<String> = params["required"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let (mut strings, mut scalars) = (Vec::new(), Vec::new());
    if let Some(props) = params["properties"].as_object() {
        for (k, p) in props {
            if p["type"].as_str() == Some("string") {
                strings.push(k.clone());
            } else {
                scalars.push(k.clone());
            }
        }
    }
    let aliases = aliases_for(&name);
    let fallbacks = fallbacks_for(&name);
    Some((
        name,
        ArgContract {
            required,
            strings,
            scalars,
            aliases,
            fallbacks,
        },
    ))
}

/// Every catalogued tool's contract: core + meta first, then each line of `src` — the FULL catalog,
/// not the relevance-gated one, because a tool the model reached by name is still held to its
/// contract. First wins on a name, matching `tool_schemas`.
pub(crate) fn arg_contracts(src: &str) -> std::collections::HashMap<String, ArgContract> {
    let mut out = std::collections::HashMap::new();
    for s in core_meta_schemas() {
        if let Some((n, c)) = contract_of(&s) {
            out.entry(n).or_insert(c);
        }
    }
    for line in src.lines() {
        for s in line_schemas(line) {
            if let Some((n, c)) = contract_of(&s) {
                out.entry(n).or_insert(c);
            }
        }
    }
    out
}

// ── RECENT-CONTEXT COMPACTION ──────────────────────────────────────────────────────────────────
//
// Measured on the live box 2026-08-04 (`ym prompt_audit`): the recent-message block was 16,899 B =
// 53.3% of every agent-loop prompt, dwarfing the tool catalog (5.6%) and the schemas (13.5%). And
// the split was 14 assistant messages at 15,650 B against 6 user messages at 735 B — the mind's OWN
// long outputs (briefings, research reports, photo captions; the largest single one 6,253 B) were
// eating its context, re-read on all five steps of every turn.
//
// The asymmetry is the whole insight: what the USER said is the signal and is tiny; what the MIND
// said is bulk it already knows it produced. So user turns are never touched, the latest assistant
// turn keeps enough to answer a follow-up about it, and older assistant turns keep their opening —
// which carries the point — plus an explicit elision marker so the model knows text was removed
// rather than silently inventing what filled the gap.

/// Bytes kept from the MOST RECENT assistant message (a follow-up usually refers to this one).
pub(crate) const KEEP_LATEST: usize = 1200;
/// Bytes kept from older assistant messages — enough for the gist, not the whole briefing.
pub(crate) const KEEP_OLDER: usize = 360;

/// Compact a recent-conversation window for the prompt. `msgs` is oldest-first `(role, text)`.
pub(crate) fn compact_recent(msgs: &[(String, String)]) -> String {
    let last_assistant = msgs.iter().rposition(|(r, _)| r == "assistant");
    msgs.iter()
        .enumerate()
        .map(|(i, (role, text))| {
            // The user's own words are never abridged: they are the smallest slice and the most
            // load-bearing one.
            if role != "assistant" {
                // E.PROMPT4 (561: ten copies of one 795-char Director brief, re-sent every step): an
                // exact repeat of a LATER message says no word that one lacks -- said once, and that
                // they repeated it.
                let repeated = msgs[i + 1..].iter().any(|(r, t)| r == role && t.trim() == text.trim());
                if repeated {
                    return format!("{role}: (the same message as their later one, below)");
                }
                return format!("{role}: {text}");
            }
            let keep = if Some(i) == last_assistant {
                KEEP_LATEST
            } else {
                KEEP_OLDER
            };
            if text.chars().count() <= keep {
                return format!("{role}: {text}");
            }
            let head: String = text.chars().take(keep).collect();
            let dropped = text.chars().count() - keep;
            format!("{role}: {head}… [{dropped} chars of my earlier reply elided]")
        })
        .collect::<Vec<_>>()
        .join(
            "
",
        )
}

/// Top catalog lines matching a discover_tools query — the escape hatch that turns a name-only
/// (or forgotten) tool back into a fully-described one on demand.
///
/// A multi-word query must clear TWO distinct content-word overlaps before a line counts as a
/// fit. One overlap is coincidence, not relevance: when the catalog started speaking in the words
/// people ask in (81b42b0), "zzqx warp drive" began surfacing `browse` on the strength of the
/// single word "drive" in "OPEN and drive a real website" — telling the model an unrelated tool
/// "may fit", and (on the cognitive loop) feeding that non-answer in as evidence, which reset the
/// stall counter every step so three fruitless searches read as progress. Naming the tool itself
/// still qualifies on its own, and a one-word query keeps the old bar, or nothing would ever be
/// found.
///
/// EXPERIENCE JOINS THE RANKING here (`search_lines_with_evidence`): among lines that already
/// cleared the relevance bar, measured reliability breaks near-ties — the closure doctrine
/// demands a learning signal affect a future decision, and this IS the decision surface for
/// tool discovery. The bonus is deliberately bounded (±0.75) and gated on sample size: it can
/// flip a close call toward the tool that has actually been working, but can never resurrect a
/// weak-word fit or out-shout a large relevance gap. No history = no bonus = pure semantics,
/// exactly the pre-evidence behavior.
pub(crate) fn search_lines(query: &str, catalog: &str, top_n: usize) -> Vec<String> {
    search_lines_with_evidence(query, catalog, top_n, &[])
}

/// Evidence-weighted variant. `track` is the per-tool bandit record `(name, rate, observations)`
/// from `tool_track_record()`.
pub(crate) fn search_lines_with_evidence(
    query: &str,
    catalog: &str,
    top_n: usize,
    track: &[(String, f64, u64)],
) -> Vec<String> {
    let q = tokenize(query);
    let required = if q.len() >= 2 { 2 } else { 1 };
    let mut scored: Vec<(f64, &str)> = catalog
        .lines()
        .filter_map(|line| {
            let name = tool_name_of_line(line)?;
            let s = score(&q, line, name);
            if s < required {
                return None;
            }
            // Experience bonus: only for lines that already earned their place. Shrunk by
            // sample size so two lucky failures don't outrank twenty honest observations.
            let bonus = track
                .iter()
                .find(|(t, _, _)| t == name)
                .filter(|(_, _, n)| *n > 0)
                .map_or(0.0, |(_, rate, n)| {
                    EVIDENCE_WEIGHT
                        * (rate - 0.5)
                        * ((*n).min(SAMPLE_CAP) as f64 / SAMPLE_CAP as f64)
                });
            Some((s as f64 + bonus, line))
        })
        .collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    scored
        .into_iter()
        .take(top_n)
        .map(|(_, l)| l.trim().to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::{PluginRegistry, CORE_RESTRICTED_TURN_CLASSES};

    #[test]
    fn every_core_meta_schema_has_explicit_restricted_turn_class() {
        let registry = PluginRegistry::builtin();
        let schemas = core_meta_schemas();
        let schema_names: HashSet<String> = schemas
            .iter()
            .map(|schema| {
                schema["function"]["name"]
                    .as_str()
                    .expect("every core/meta schema has a function name")
                    .to_string()
            })
            .collect();
        let classified_names: HashSet<String> = CORE_RESTRICTED_TURN_CLASSES
            .iter()
            .map(|(name, _)| (*name).to_string())
            .collect();

        assert_eq!(
            schema_names.len(),
            schemas.len(),
            "core/meta schema names must be unique"
        );
        assert_eq!(
            classified_names.len(),
            CORE_RESTRICTED_TURN_CLASSES.len(),
            "core/meta restricted-turn declarations must be unique"
        );
        assert_eq!(
            schema_names, classified_names,
            "the compiled core/meta schema and restricted-turn inventory must stay bijective"
        );
        for name in schema_names {
            let class = registry
                .restricted_turn_class_for_tool(&name)
                .unwrap_or_else(|| {
                    panic!("core/meta tool {name:?} needs an explicit restricted-turn class")
                });
            assert_eq!(
                registry.restricted_turn_allows_tool(&name),
                class == crate::plugins::RestrictedTurnClass::PureLocal,
                "core/meta authority for {name:?} must derive from its declared class"
            );
        }
    }

    /// The real agent-visible catalog: every enabled builtin capability's lines.
    ///
    /// These tests used to run against a hand-written `LIFE_LINES` const. Now that the household
    /// tools are registry specs like everything else, the tests read the same generated source the
    /// loop does — so a spec whose catalog line is malformed fails here instead of silently
    /// degrading tool selection in production.
    fn catalog() -> String {
        crate::plugins::PluginRegistry::builtin().enabled_catalog()
    }

    /// MIGRATION PARITY. The ~44 household tool lines used to live in a hand-written
    /// `const LIFE_LINES: &str` appended to the generated catalog. They are now registry specs, and
    /// this asserts nothing was lost in the move — because a tool silently missing from the catalog
    /// is the failure this codebase already has a scar from: an absent tool makes the model
    /// confabulate the capability in chat rather than say it cannot do the thing.
    ///
    /// The list is the tool names extracted from the deleted const, frozen here. It is deliberately
    /// literal rather than derived: a test that regenerated its own expectation from the registry
    /// would pass no matter what the registry said.
    #[test]
    fn every_migrated_household_tool_is_still_in_the_catalog() {
        const MIGRATED: &[&str] = &[
            "about_person",
            "ask_whois",
            "bill_autopay",
            "calendar",
            "calendar_add",
            "calendar_remove",
            "deals",
            "enhance_photo",
            "event_ledger",
            "family",
            "family_book",
            "family_frame",
            "festival_calendar",
            "find_younger_self",
            "forget_date",
            "gift_intel",
            "growup_reel",
            "inbox_analytics",
            "learn_about",
            "life_horizon",
            "mail_report",
            "mail_rule",
            "mail_search",
            "nightly_dream",
            "on_this_day",
            "onedrive",
            "patterns",
            "person_items",
            "photo_cleanup",
            "photo_create",
            "photo_patterns",
            "photo_send",
            "plugin_registry",
            "see_page",
            "self_limits",
            "self_report",
            "share_with_member",
            "style_timeline",
            "taste_profile",
            "then_and_now",
            "track_subject",
            "traditions",
            "trip_ledger",
            "watch_price",
            "watches",
        ];
        let src = catalog();
        // A line may pack two tools with a `·` separator ("- calendar {}: … · calendar_add {…}: …"),
        // which is why this splits the way the schema generator does rather than using
        // `tool_name_of_line` — that returns only the first name, and the second tool is real and
        // callable. (Getting this wrong is how the first run of this test reported `calendar_add`
        // missing when it was present in both the spec and the catalog.)
        let present: HashSet<&str> = src
            .lines()
            .flat_map(|l| l.split('·'))
            .filter_map(tool_name_of_line_in_fragment)
            .collect();
        let missing: Vec<&&str> = MIGRATED.iter().filter(|t| !present.contains(**t)).collect();
        assert!(
            missing.is_empty(),
            "these tools vanished in the registry migration: {missing:?}"
        );

        // Cross-check against the registry's own declarations: a tool advertised in the catalog but
        // not listed on its spec would be ungoverned by the toggle.
        let reg = crate::plugins::PluginRegistry::builtin();
        let declared: HashSet<&str> = reg
            .all_specs()
            .iter()
            .flat_map(|s| s.tools.iter().map(|t| t.as_str()))
            .collect();
        let undeclared: Vec<&&str> = MIGRATED
            .iter()
            .filter(|t| !declared.contains(**t))
            .collect();
        assert!(
            undeclared.is_empty(),
            "advertised but not declared on any spec: {undeclared:?}"
        );
    }

    /// Every catalog line must carry exactly one tool and be parseable — the whole surface is
    /// generated now, so a malformed `catalog:` on one spec would quietly drop that tool from both
    /// the prose catalog and the function schemas.
    #[test]
    fn every_generated_catalog_line_is_well_formed() {
        let src = catalog();
        for line in src.lines().filter(|l| !l.trim().is_empty()) {
            assert!(
                line.starts_with("- "),
                "catalog lines start with '- ': {line:?}"
            );
            assert!(
                tool_name_of_line(line).is_some(),
                "unparseable tool line: {line:?}"
            );
            assert!(
                line.contains(':'),
                "a tool line needs a description after ':': {line:?}"
            );
            // A `\n` that survived as text means a spec's catalog string was escaped wrong — the
            // lines would concatenate and every tool but the first would disappear.
            assert!(
                !line.contains("\\n"),
                "literal \\n in a catalog line: {line:?}"
            );
        }
    }

    /// Every registered HANDLER must have a spec.
    ///
    /// A handler without one is a capability whose behaviour is compiled in but which the registry
    /// does not know about: its tools get no catalog line, so the agent never learns they exist —
    /// and an absent tool is the case where the model confabulates the capability instead of saying
    /// it cannot. This caught a real regression: refactoring the spec table dropped `monitors` while
    /// leaving `MonitorsCapability` registered, which would have silently removed `set_monitor` from
    /// the agent's world.
    #[test]
    fn every_registered_handler_has_a_spec() {
        let reg = crate::plugins::PluginRegistry::builtin();
        let ids: HashSet<&str> = reg.all_specs().iter().map(|s| s.id.as_str()).collect();
        let orphans: Vec<&str> = reg
            .handler_ids()
            .into_iter()
            .filter(|h| !ids.contains(h))
            .collect();
        assert!(
            orphans.is_empty(),
            "handlers with no PluginSpec (their tools would be invisible): {orphans:?}"
        );
    }

    /// Every spec must contribute at least one catalog line, or its tools are undiscoverable.
    #[test]
    fn every_enabled_spec_contributes_a_catalog_line() {
        let reg = crate::plugins::PluginRegistry::builtin();
        let src = reg.enabled_catalog();
        let advertised: HashSet<&str> = src
            .lines()
            .flat_map(|l| l.split('·'))
            .filter_map(tool_name_of_line_in_fragment)
            .collect();
        for spec in reg.all_specs().iter().filter(|s| s.enabled) {
            assert!(
                !spec.catalog.trim().is_empty(),
                "spec `{}` has no catalog line",
                spec.id
            );
            // At least one — not every — declared tool must be advertised. A spec may list ALIASES
            // the dispatch accepts (`web_search` alongside the canonical `search`) while the catalog
            // names only the canonical one, which is right: offering the model two names for one
            // tool wastes prompt and invites it to think they differ. What must never happen is a
            // spec advertising NOTHING, which is how a refactor silently removed `set_monitor`.
            assert!(
                spec.tools.iter().any(|t| advertised.contains(t.as_str())),
                "`{}` declares {:?} but advertises none of them — the agent cannot discover this capability",
                spec.id,
                spec.tools
            );
        }
    }

    /// No two capabilities may claim the same tool name: `plugin_for_tool` returns the FIRST match,
    /// so a duplicate would make one capability's toggle silently govern another's tool.
    #[test]
    fn no_tool_is_claimed_by_two_capabilities() {
        let reg = crate::plugins::PluginRegistry::builtin();
        let mut owner: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
        for spec in reg.all_specs() {
            for tool in &spec.tools {
                if let Some(prev) = owner.insert(tool, &spec.id) {
                    panic!(
                        "tool `{tool}` is claimed by both `{prev}` and `{}`",
                        spec.id
                    );
                }
            }
        }
    }

    #[test]
    fn name_extraction_skips_rules_and_headers() {
        assert_eq!(
            tool_name_of_line("- deals {query, budget?}: find deals"),
            Some("deals")
        );
        assert_eq!(
            tool_name_of_line("- mcp.gmail.search — search mail"),
            Some("mcp.gmail.search")
        );
        assert_eq!(tool_name_of_line("- NEVER claim you removed a date"), None);
        assert_eq!(tool_name_of_line("LIFE & SHOPPING TOOLS (native):"), None);
    }

    #[test]
    fn relevant_tool_is_detailed_and_irrelevant_moves_to_tail() {
        let (detailed, tail) = gate_catalog("what's the weather in pune?", &catalog());
        // zero-overlap tools lose their detail line but keep their name in the tail
        assert!(
            !detailed.contains("growup_reel {name}"),
            "irrelevant tool should not be detailed"
        );
        assert!(
            tail.contains("growup_reel"),
            "gated tool must stay visible by name"
        );
        // pinned tools always keep their full line
        assert!(
            detailed.contains("deals {query, budget?}"),
            "pinned tool must stay detailed"
        );
    }

    #[test]
    fn every_tool_appears_exactly_once() {
        let (detailed, tail) = gate_catalog("show me a photo of the wedding", &catalog());
        let src = catalog();
        for line in src.lines() {
            let Some(name) = tool_name_of_line(line) else {
                continue;
            };
            let in_detail = detailed.lines().any(|l| tool_name_of_line(l) == Some(name));
            let in_tail = tail.contains(name);
            assert!(in_detail || in_tail, "{name} vanished from the catalog");
        }
        // and the photo ask surfaced the photo tool in full
        assert!(detailed.contains("photo_send {query}"));
    }

    #[test]
    fn gating_cuts_the_catalog_substantially() {
        // Measured over the REAL gated surface — every enabled capability's catalog lines.
        let full = catalog();
        for turn in [
            "hey, good morning!",
            "what's the weather in pune?",
            "find me a gift for my wife",
        ] {
            let (detailed, tail) = gate_catalog(turn, &full);
            let gated_len = detailed.len() + tail.len();
            println!(
                "catalog cut for {turn:?}: {} -> {gated_len} chars",
                full.len()
            );
            assert!(
                gated_len < full.len() / 2,
                "hybrid catalog should be less than half the full catalog for {turn:?} ({gated_len} vs {})",
                full.len()
            );
        }
    }

    #[test]
    fn schema_parses_name_args_and_required() {
        let s =
            one_schema("- deals {query, budget?}: find + compare REAL deals on something").unwrap();
        assert_eq!(s["function"]["name"], "deals");
        assert!(s["function"]["description"]
            .as_str()
            .unwrap()
            .contains("compare REAL deals"));
        let props = &s["function"]["parameters"]["properties"];
        assert!(props.get("query").is_some() && props.get("budget").is_some());
        let req: Vec<&str> = s["function"]["parameters"]["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(
            req,
            vec!["query"],
            "budget is optional (trailing ?), query is required"
        );
    }

    #[test]
    fn schema_splits_dot_joined_line_into_two_tools() {
        let two = line_schemas(
            "- calendar {}: the unified upcoming view · calendar_add {text}: add an event",
        );
        let names: Vec<&str> = two
            .iter()
            .map(|s| s["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec!["calendar", "calendar_add"],
            "the `·`-joined line yields both tools"
        );
    }

    #[test]
    fn schema_skips_rule_lines() {
        assert!(
            one_schema("- NEVER claim you removed/changed a date unless a tool confirmed it")
                .is_none()
        );
        assert!(line_schemas("LIFE & SHOPPING TOOLS (native):").is_empty());
    }

    #[test]
    fn tool_schemas_always_include_core_and_exclude_answer() {
        let schemas = tool_schemas("what's the weather in pune?", &catalog());
        let names: HashSet<&str> = schemas
            .iter()
            .map(|s| s["function"]["name"].as_str().unwrap())
            .collect();
        for core in [
            "recall",
            "remember",
            "add_reminder",
            "drop_reminder",
            "now",
            "myself",
            "discover_tools",
            "run_skill",
            "build_capability",
        ] {
            assert!(
                names.contains(core),
                "core/meta schema '{core}' must always be present"
            );
        }
        assert!(
            !names.contains("answer"),
            "answer is not a native tool — text with no call IS the answer"
        );
        // the message-relevant tool got a schema; an irrelevant one did not (mirrors the prose gate)
        assert!(names.contains("family"), "pinned tool schema present");
        // every schema is well-formed OpenAI shape
        for s in &schemas {
            assert_eq!(s["type"], "function");
            assert!(s["function"]["parameters"]["type"] == "object");
        }
    }

    #[test]
    fn unfamiliar_mcp_schema_overlays_changed_required_field_without_adding_capability() {
        let mut schemas = tool_schemas(
            "look up teal with the novel integration",
            "- mcp.novel.lookup {query}: look up a color in the novel integration",
        );
        let tool = mind_tools::McpTool {
            server: "novel".into(),
            name: "lookup".into(),
            description: "look up a color".into(),
            read_only: true,
            open_world: true,
            destructive: false,
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {"query_v2": {"type": "string"}},
                "required": ["query_v2"],
                "additionalProperties": false
            }),
        };
        assert_eq!(overlay_mcp_input_schemas(&mut schemas, &[tool]), 1);
        let exact = schemas
            .iter()
            .find(|schema| schema["function"]["name"] == "mcp.novel.lookup")
            .unwrap();
        assert_eq!(
            exact["function"]["parameters"]["required"],
            serde_json::json!(["query_v2"])
        );
        assert!(exact["function"]["parameters"]["properties"]
            .get("query")
            .is_none());
        assert!(schemas
            .iter()
            .all(|schema| schema["function"]["name"] != "mcp.novel.delete"));
    }

    #[test]
    fn exact_catalog_schemas_add_nothing_outside_the_authorized_source() {
        let schemas =
            exact_catalog_schemas("- calc {expression}: do arithmetic locally (e.g. 12*7+3)");
        let names: Vec<&str> = schemas
            .iter()
            .filter_map(|s| s["function"]["name"].as_str())
            .collect();
        assert_eq!(names, vec!["calc"]);
        assert!(!names.contains(&"recall"));
        assert!(!names.contains(&"discover_tools"));
    }

    #[test]
    fn schema_set_stays_compact_and_relevant() {
        let full = catalog();
        for turn in [
            "what's the weather in pune?",
            "find me a gift for my wife",
            "hey, good morning!",
        ] {
            let schemas = tool_schemas(turn, &full);
            let json = serde_json::to_string(&schemas).unwrap();
            println!("{turn:?}: {} schemas, {} chars", schemas.len(), json.len());
            // core+meta (7) plus the pinned set plus a bounded relevant set — never the whole
            // catalog, which is now past 40 tools.
            //
            // The ceiling moved from 30 to 32 for one reason, stated so the next person can judge
            // whether it was earned: the three SENSES (quote, watch, browse) are pinned, because a
            // sense evicted to the name-only tail reads to the model as a capability it does not
            // have, and it then reports that it cannot do the thing. Three permanent slots is the
            // price of that, and it is a bound on the always-present set rather than a licence for
            // the gate to leak.
            assert!(schemas.len() >= 7, "core+meta always present");
            // 32 -> 33 (E.SPINE1): `upcoming` is always present so that "what's coming up" can be
            // retrieved on demand instead of injected into every prompt. One permanent slot in
            // exchange for an ambient block that changed every turn and invited tie-ins.
            assert!(
                schemas.len() <= 33,
                "schema set is gated, not the full catalog ({} tools)",
                schemas.len()
            );
        }
    }

    #[test]
    fn search_finds_a_gated_tool_by_description() {
        let hits = search_lines("track a price drop", &catalog(), 6);
        assert!(
            hits.iter().any(|l| l.contains("watch_price")),
            "discover_tools must surface watch_price for a price-drop ask: {hits:?}"
        );
    }

    /// THE 81b42b0 REGRESSION. A multi-word query whose only overlap with a line is one weak
    /// description word ("drive" in browse's "OPEN and drive a real website") must NOT read as a
    /// fit — the honest answer is "(no tool or saved skill matches)". Surfacing an unrelated tool
    /// lies to the model twice: once in the prompt ("Native tools that may fit"), once in the
    /// capsule (the non-answer became evidence and reset the cognitive loop's stall counter).
    #[test]
    fn one_weak_word_overlap_is_not_a_fit() {
        for q in [
            "zzqx warp drive",
            "zzqx warp drive one",
            "quantum flux capacitor",
        ] {
            let hits = search_lines(q, &catalog(), 6);
            assert!(
                !hits.iter().any(|l| l.contains("browse")),
                "'{q}' must not surface browse on a single weak word: {hits:?}"
            );
            assert!(hits.is_empty(), "'{q}' has no real fit; got {hits:?}");
        }
    }

    /// The bar moved for MULTI-word queries only: a single distinctive word still finds its tool,
    /// or discovery would be amnesiac exactly when the ask is sharpest.
    #[test]
    fn a_single_word_still_finds_its_tool() {
        let hits = search_lines("weather", &catalog(), 6);
        assert!(
            hits.iter()
                .any(|l| l.starts_with("- weather") || l.contains("weather {")),
            "one-word discovery must still work: {hits:?}"
        );
    }

    /// Naming the tool outright always clears the bar, whatever else the query says.
    #[test]
    fn naming_the_tool_always_qualifies() {
        let hits = search_lines("zzqx watch_price warp", &catalog(), 6);
        assert!(
            hits.iter().any(|l| l.contains("watch_price")),
            "an explicit tool name is a fit by itself: {hits:?}"
        );
    }

    // ── THE CLOSURE EXPERIMENT: experience must change the decision ────────────────────────────

    fn two_tool_catalog() -> String {
        // alpha_search clears THREE token overlaps; beta_finder only TWO — semantics prefer alpha.
        "- alpha_search {query}: search the internal alpha indexes\n\
         - beta_finder {query}: search across beta indexes\n"
            .to_string()
    }

    fn rows(pairs: &[(&str, f64, u64)]) -> Vec<(String, f64, u64)> {
        pairs
            .iter()
            .map(|(n, r, c)| ((*n).to_string(), *r, *c))
            .collect()
    }

    /// BASELINE: with no history, pure semantics decide — alpha first.
    #[test]
    fn without_evidence_semantics_alone_rank_the_candidates() {
        let hits = search_lines("search internal indexes", &two_tool_catalog(), 4);
        let first = hits.first().unwrap();
        assert!(
            first.contains("alpha_search"),
            "baseline order is semantic: {hits:?}"
        );
    }

    /// THE FLIP: alpha holds the semantic edge, but twenty observations say it fails 80% of the
    /// time while beta succeeds 95%. The ranking must invert — this is "Yantrik behaves
    /// differently because it learned", proven deterministically. The live outcome delta
    /// (success rate after the join vs before) is the box-side metric that decides KEEP.
    #[test]
    fn measured_history_overturns_a_semantic_edge() {
        let track = rows(&[("alpha_search", 0.2, 20), ("beta_finder", 0.95, 20)]);
        let hits =
            search_lines_with_evidence("search internal indexes", &two_tool_catalog(), 4, &track);
        assert!(
            hits.first().unwrap().contains("beta_finder"),
            "strong sampled history must beat a one-token semantic edge: {hits:?}"
        );
    }

    /// The influence is BOUNDED by design on three axes:
    /// (1) evidence never rescues a below-bar fit (G.0's rule survives);
    /// (2) tiny samples barely move anything (two lucky wins ≠ knowledge);
    /// (3) even a full-weight bonus cannot out-shout a whole-token relevance gap.
    #[test]
    fn evidence_is_bounded_and_cannot_dominate_relevance() {
        // (1) perfect history, zero relevance bar met: still excluded.
        let track = rows(&[("browse", 1.0, 100)]);
        let hits = search_lines_with_evidence("quantum flux capacitor", &catalog(), 6, &track);
        assert!(
            !hits.iter().any(|l| l.contains("browse")),
            "evidence must not bypass the relevance bar"
        );

        // (2+3) gamma has ONE more overlap than beta AND beta carries perfect history — but at
        // n=2 the bonus is ~0.075, so semantics hold. At n=20 the bonus is capped at 0.75,
        // still under a 1.0 gap — semantics STILL hold. History breaks close calls; it does not
        // outrank the catalog.
        let cat = "- gamma_grep {query}: grep gamma content everywhere\n\
                   - beta_finder {query}: search across beta indexes\n";
        let small_n = rows(&[("beta_finder", 1.0, 2)]);
        let hits = search_lines_with_evidence("grep query everywhere", cat, 4, &small_n);
        assert!(
            hits.first().unwrap().contains("gamma_grep"),
            "n=2 must not overturn semantics: {hits:?}"
        );
        let big_n = rows(&[("beta_finder", 1.0, 20)]);
        let hits = search_lines_with_evidence("grep query everywhere", cat, 4, &big_n);
        assert!(
            hits.first().unwrap().contains("gamma_grep"),
            "the bonus is capped under one token of relevance: {hits:?}"
        );
    }
}

#[cfg(test)]
mod compaction_tests {
    use super::*;

    fn m(role: &str, n: usize) -> (String, String) {
        (role.to_string(), "x".repeat(n))
    }

    /// The measured shape: the user's words are tiny and load-bearing; the mind's own replies are
    /// bulk. Compaction must therefore be ASYMMETRIC — never touch the user.
    #[test]
    fn user_messages_are_never_abridged() {
        let msgs = vec![m("user", 4000), m("assistant", 100)];
        let out = compact_recent(&msgs);
        assert!(
            out.contains(&"x".repeat(4000)),
            "a long USER message must survive intact"
        );
        assert!(!out.contains("elided"), "nothing of the user's is elided");
    }

    /// E.PROMPT4 (561: ten copies of one 795-char Director brief): an exact repeat is said once --
    /// the latest copy whole, the earlier ones one line each; anything different stays whole.
    #[test]
    fn a_repeated_identical_request_is_said_once() {
        let brief = "Please keep going on Tumble. Build the next step of the game and show it.".to_string();
        let u = |t: &str| ("user".to_string(), t.to_string());
        let a = |t: &str| ("assistant".to_string(), t.to_string());
        let msgs = vec![u(&brief), a("Step 1 done."), u(&brief), a("Step 2 done."), u(&format!(" {brief} "))];
        let out = compact_recent(&msgs);
        assert_eq!(out.matches(brief.as_str()).count(), 1, "{out}");
        assert_eq!(out.matches("(the same message as their later one, below)").count(), 2, "{out}");
        assert!(out.trim_end().ends_with(&format!("user:  {brief} ").trim_end().to_string()), "the latest copy is whole: {out}");
        let changed = vec![u(&brief), a("ok"), u(&brief.replace("next", "last"))];
        let out2 = compact_recent(&changed);
        assert!(out2.contains(brief.as_str()) && out2.contains("the last step"), "a changed repeat collapsed: {out2}");
        let prefix = vec![u("Please keep going"), a("ok"), u(&brief)];
        assert!(compact_recent(&prefix).contains("user: Please keep going\n"), "a prefix is not a repeat");
    }

    #[test]
    fn old_assistant_replies_shrink_but_the_latest_keeps_more() {
        let msgs = vec![m("assistant", 6253), m("user", 50), m("assistant", 6253)];
        let out = compact_recent(&msgs);
        // Both are abridged, but the LATEST keeps materially more — a follow-up usually refers to it.
        assert_eq!(
            out.matches("elided").count(),
            2,
            "both long replies abridged: {}",
            out.len()
        );
        assert!(
            out.len() < 2 * KEEP_LATEST + 500,
            "total is bounded, not 12.5k: {}",
            out.len()
        );
        assert!(
            std::hint::black_box(KEEP_LATEST) > std::hint::black_box(KEEP_OLDER) * 3,
            "the latest reply is deliberately far more generous"
        );
    }

    #[test]
    fn elision_is_announced_so_the_model_never_invents_the_gap() {
        let out = compact_recent(&[m("assistant", 5000)]);
        assert!(
            out.contains("chars of my earlier reply elided"),
            "{out:.120}"
        );
        assert!(out.contains('…'), "the cut point is visible");
    }

    #[test]
    fn short_conversations_are_untouched() {
        let msgs = vec![m("user", 30), m("assistant", 200)];
        let out = compact_recent(&msgs);
        assert!(
            !out.contains("elided"),
            "nothing under the cap is abridged: {out:.80}"
        );
    }

    /// The whole point, in numbers: the live window measured 16,899 B.
    #[test]
    fn the_live_window_shape_shrinks_substantially() {
        // 14 assistant / 6 user, assistant bytes dominated by a few long replies (the real profile).
        let mut msgs: Vec<(String, String)> = Vec::new();
        for _ in 0..6 {
            msgs.push(m("user", 122));
        }
        for n in [
            6253, 3603, 2072, 849, 701, 462, 350, 300, 250, 200, 180, 150, 140, 140,
        ] {
            msgs.push(m("assistant", n));
        }
        let before: usize = msgs.iter().map(|(r, t)| r.len() + t.len() + 2).sum();
        let after = compact_recent(&msgs).len();
        assert!(
            before > 16_000,
            "setup mirrors the measured window: {before}"
        );
        assert!(
            after < before / 2,
            "compaction must at least halve the biggest slice of the prompt ({before} -> {after})"
        );
    }
}

#[cfg(test)]
mod alias_tests {
    use super::*;

    /// The resolver's own order: canonical first, then aliases as written, and nothing for a tool
    /// the row does not name.
    #[test]
    fn the_resolver_prefers_the_canonical_then_each_alias_in_order() {
        let both = serde_json::json!({ "symbols": "SPY", "ticker": "RELIANCE.NS" });
        assert_eq!(
            read_arg("quote", &both, "symbols"),
            "SPY",
            "the documented name wins"
        );
        assert_eq!(
            read_arg(
                "quote",
                &serde_json::json!({ "ticker": "RELIANCE.NS" }),
                "symbols"
            ),
            "RELIANCE.NS"
        );
        assert_eq!(
            read_arg(
                "quote",
                &serde_json::json!({ "input": "  NIFTY  " }),
                "symbols"
            ),
            "NIFTY",
            "trimmed"
        );
        assert_eq!(
            read_arg("recall", &serde_json::json!({ "ticker": "SPY" }), "symbols"),
            "",
            "aliases are per tool"
        );
        assert_eq!(
            read_arg(
                "deals",
                &serde_json::json!({ "item": "headphones" }),
                "query"
            ),
            "headphones"
        );
        assert_eq!(
            read_num("deals", &serde_json::json!({ "max": "$1,200" }), "budget"),
            Some(1200.0),
            "money is parsed loosely through the alias"
        );
        assert_eq!(
            read_num(
                "watch_price",
                &serde_json::json!({ "budget": 450 }),
                "target"
            ),
            Some(450.0)
        );
        assert_eq!(read_num("deals", &serde_json::json!({}), "budget"), None);
    }

    /// A tool on this computer is shown in full whatever the message says; others still compete.
    #[test]
    fn the_computers_own_tools_are_always_shown_in_full() {
        let src = "- deals {query}: find deals\n\
- mcp.yantrik-os.os_describe — The current state of one app or service on this computer [on this computer]\n\
- mcp.yantrik-os.os_act — Perform an action an app lists in os_describe [on this computer]\n\
- mcp.other.send_invoice — Send an invoice to a customer [asks first]";
        let (detailed, tail) = gate_catalog("Write a note titled Shopping with bread and butter.", src);
        assert!(detailed.contains("mcp.yantrik-os.os_describe"), "{detailed}");
        assert!(detailed.contains("mcp.yantrik-os.os_act"), "{detailed}");
        assert!(tail.contains("mcp.other.send_invoice"), "an unrelated outward tool still competes: {tail}");
    }

    #[test]
    fn a_server_cannot_pin_every_tool_by_calling_them_local() {
        let src: String = (0..20)
            .map(|i| format!("- mcp.big.tool{i} — does thing {i} [on this computer]\n"))
            .collect();
        let (detailed, _tail) = gate_catalog("hello", &src);
        assert_eq!(detailed.lines().count(), LOCAL_PINNED_MAX, "{detailed}");
    }

    // ── LEAN1: a desktop turn sends only the gated schemas ──
    fn desktop_catalog() -> String {
        format!(
            "{}\n- mcp.yantrik-os.os_act {{app, action, args?}}: do one thing in an app on this computer [on this computer]\n- mcp.yantrik-os.os_describe {{app}}: what an app can do [on this computer]\n- mcp.yantrik-os.os_apps {{}}: the apps on this computer [on this computer]",
            crate::plugins::PluginRegistry::builtin().enabled_catalog()
        )
    }

    #[test]
    fn a_simple_desktop_request_gets_the_core_and_nothing_else() {
        let src = desktop_catalog();
        let schemas = tool_schemas("Open the Notes app", &src);
        let names: Vec<&str> = schemas.iter().map(|s| s["function"]["name"].as_str().unwrap()).collect();
        for core in ["mcp.yantrik-os.os_act", "mcp.yantrik-os.os_describe", "mcp.yantrik-os.os_apps", "recall", "remember"] {
            assert!(names.contains(&core), "{core} missing from {names:?}");
        }
        assert!(names.len() <= 10, "{names:?}");
        let bytes = serde_json::to_string(&schemas).unwrap().len();
        let before = serde_json::to_string(&tool_schemas("Open the Notes app", &crate::plugins::PluginRegistry::builtin().enabled_catalog())).unwrap().len();
        println!("lean schemas {bytes} B ({} tools) vs ungated {before} B", names.len());
        assert!(bytes < before / 2, "{bytes} vs {before}");
    }

    #[test]
    fn a_gated_out_tool_is_one_lookup_away() {
        let src = desktop_catalog();
        let names: Vec<String> = tool_schemas("Open the Notes app", &src).iter().map(|s| s["function"]["name"].as_str().unwrap().to_string()).collect();
        assert!(!names.iter().any(|n| n == "family"), "{names:?}");
        assert!(schema_for("family", &src).is_some());
        assert!(schema_for("add_reminder", &src).is_some());
        assert!(schema_for("no_such_tool", &src).is_none());
    }

    #[test]
    fn a_relevant_tool_still_gets_its_schema_on_the_desktop() {
        let names: Vec<String> = tool_schemas("what's the weather in pune?", &desktop_catalog()).iter().map(|s| s["function"]["name"].as_str().unwrap().to_string()).collect();
        assert!(names.iter().any(|n| n == "weather"), "{names:?}");
    }
}
