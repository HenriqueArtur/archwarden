//! `archwarden install-hooks` — wiring archwarden into a harness.
//!
//! Layer 4 of `AGENT-INTEGRATION.md` needs two halves: something that answers
//! "would this write be legal?", which is `check --file`, and something that
//! puts the question in the harness's path. This is the second half.
//!
//! # What the hook actually receives
//!
//! `AGENT-INTEGRATION.md:168` described the installed command as
//! `archwarden check --file $CLAUDE_FILE_PATH`. Claude Code does not pass the
//! path in the environment: a hook is handed the event as JSON on stdin, with
//! the write's target under `tool_input.file_path`. Correction C15.
//!
//! So the installed command is `archwarden hook claude-code`, which reads that
//! payload itself. One binary and no shell quoting, rather than a one-liner
//! that would need `jq` the user may not have.
//!
//! # Naming a command the harness can actually run
//!
//! That bare command was wrong for the way archwarden is installed. As a dev
//! dependency it lives in `node_modules/.bin`, which is on the PATH of a
//! `package.json` script and of nothing else — and a harness runs a hook as
//! its own process, not through npm. The hook would have failed with "command
//! not found" on every write.
//!
//! Three answers, in this order, and none of them needs configuring:
//!
//! 1. **`./node_modules/.bin/archwarden`, when it is there.** The relative path
//!    survives being committed, where an absolute one names this machine and
//!    this platform's package. It starts a process rather than a package
//!    manager, and — the reason to prefer it rather than merely allow it — it
//!    cannot reach the registry. `npx archwarden` with nothing installed
//!    locally *fetches* archwarden, so a project that dropped the dependency
//!    keeps a hook that works, quietly, at a version nobody chose.
//! 2. **`npx archwarden`, for a `package.json` with nothing installed yet.**
//!    The dependency may arrive later and `npx` finds it then. It also walks up
//!    for a hoisted install.
//! 3. **`archwarden`, otherwise.** No `package.json` means the binary came from
//!    a release archive and is on the PATH already; prefixing `npx` there would
//!    ask npm to fetch a package the user never installed.
//!
//! Detected rather than chosen, because a flag is a thing to get wrong and the
//! filesystem already knows the answer.
//!
//! # Editing a file that is not ours
//!
//! `.claude/settings.json` belongs to the user, and "belongs to" is meant
//! strictly: the `hooks` key is replaced inside their own bytes and every other
//! byte is left alone.
//!
//! It used to round-trip the document through `serde_json`, which produced
//! valid JSON and *a different file*. One repository groups about 180
//! permission entries into sections with blank lines; a serialiser cannot know
//! that and re-flowed the lot, so adding one hook arrived as a diff nobody
//! could review. `preserve_order` had already been reached for to stop keys
//! being alphabetised — the same problem, one size smaller, solved one case at
//! a time until the general answer was to stop rewriting the file.
//!
//! Everything here is still string-to-string so it can be tested without
//! touching a disk, and the edit is keyed on the command so a second run
//! updates rather than duplicates.

use serde_json::{Map, Value, json};

use crate::hook::Protocol;

/// The command, and the key archwarden recognises its own entry by, in one
/// harness's settings.
///
/// Every form it installs ends in this, so matching on it as a substring
/// recognises the `npx` one, a path someone wrote by hand, and the bare
/// command alike. An entry it failed to recognise would be duplicated on the
/// next run, and every write checked twice.
#[must_use]
pub fn ours(protocol: Protocol) -> String {
    format!("archwarden hook {}", protocol.name)
}

/// How to invoke archwarden from a process the harness starts, rather than
/// from an npm script.
///
/// See the module docs for why a node project gets `npx` and nothing else
/// does. Used for the installed command and for the commands archwarden
/// suggests in its own messages: telling an agent to run something it cannot
/// run is the same defect, one layer further out.
#[must_use]
pub fn invocation(root: &camino::Utf8Path) -> String {
    // Installed: call it where it is. Relative, so the settings file stays
    // shareable; a process rather than a package manager; and it cannot reach
    // the registry, which is the part that matters — `npx archwarden` with
    // nothing installed locally *fetches* archwarden, so a project that
    // dropped the dependency keeps a working hook at a version nobody chose.
    //
    // The leading `./` is not decoration. Without it a shell with `.` off the
    // PATH — which is every shell — still resolves this, but the form with it
    // is unambiguous about naming a file rather than a command, and that is
    // what it is.
    if root.join(LOCAL_BINARY).is_file() {
        return format!("./{LOCAL_BINARY}");
    }
    // A `package.json` with nothing installed yet: the dependency may arrive
    // later and `npx` will find it then.
    if root.join("package.json").is_file() {
        return "npx archwarden".to_owned();
    }
    "archwarden".to_owned()
}

/// Where npm puts an installed archwarden, relative to the project root.
///
/// Forward slashes on every platform: this string goes into a shell command,
/// and Windows accepts them there. The extensionless name is the right one to
/// write on Windows too — `.bin` holds `archwarden.cmd` and `PATHEXT` is what
/// finds it.
const LOCAL_BINARY: &str = "node_modules/.bin/archwarden";

/// The command to install in `root` for one harness.
#[must_use]
pub fn hook_command(root: &camino::Utf8Path, protocol: Protocol) -> String {
    format!("{} hook {}", invocation(root), protocol.name)
}

/// What an install or removal did, for a message the user can trust.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The hook was not there and now is.
    Installed,
    /// It was already there, unchanged.
    AlreadyInstalled,
    /// It was there and is gone.
    Removed,
    /// There was nothing to remove.
    NotInstalled,
}

/// Adds archwarden's hooks to one harness's `settings`, or reports they were
/// already there.
///
/// Three events, each the harness's own name for it (see [`Protocol`]):
///
/// - **Before a write**, matched to the tools that write.
/// - **The turn is over.** The pre-write hook sees one write at a time, and a
///   rule about a *group* of files cannot be judged from one of them — a
///   `presence` rule requiring three files makes all three illegal until all
///   three exist, so no order passes. This is where that class is caught.
///   Issue #61.
/// - **A session begins**, installed **with no matcher**, and that is the
///   decision rather than an omission. The event fires with a `source` and a
///   matcher is compared against it — Claude Code takes `startup`, `resume`,
///   `clear`, `compact` and `fork`. An entry naming three of them installs
///   cleanly and covers half the sessions in silence, which is issue #66's
///   stated fear and this project's recurring shape of failure. A matcher that
///   is not there cannot miss a source, including one added after this was
///   written.
///
/// `settings` is the file's current contents, or `None` when there is no file
/// yet. `command` is what to install, from [`hook_command`]. Returns the
/// contents to write, and what happened.
///
/// # Errors
/// A message naming the problem, when the file is not a JSON object.
pub fn install(
    protocol: Protocol,
    settings: Option<&str>,
    command: &str,
) -> Result<(String, Outcome), String> {
    let mut root = parse_as(settings, protocol.settings)?;

    // Each event decided on its own. A shared flag made the pre-write entry get
    // pushed a second time whenever only the stop one was missing -- an entry
    // duplicated is every write checked twice, which is the thing this module
    // recognises entries by command to avoid.
    //
    // Both run the same command, which dispatches on the event it is sent. Two
    // commands would let a hook be wired to the wrong event and answer the
    // wrong question in silence.
    let added_write = add_entry(
        protocol,
        &mut root,
        protocol.before_write,
        Some(protocol.writers),
        command,
    )?;
    let added_stop = add_entry(protocol, &mut root, protocol.turn_over, None, command)?;
    let added_session = add_entry(protocol, &mut root, protocol.session, None, command)?;

    if !added_write && !added_stop && !added_session {
        // Unchanged means unchanged: hand back the bytes that came in rather
        // than a re-rendering of them.
        return Ok((
            settings.map_or_else(|| render(&root), str::to_owned),
            Outcome::AlreadyInstalled,
        ));
    }

    Ok((written(settings, &root, "hooks"), Outcome::Installed))
}

/// Where Claude Code reads a project's MCP servers from.
///
/// Committable, and meant to be committed: it names a relative command, so the
/// server travels with the repository rather than with one machine.
pub const MCP_CONFIG: &str = ".mcp.json";

/// The name archwarden's server goes under, and what we recognise ours by.
pub const MCP_SERVER: &str = "archwarden";

/// Adds archwarden's MCP server to `config`, or reports it was already there.
///
/// `file` is the file `config` was read from, for the messages: Claude Code's
/// servers are in [`MCP_CONFIG`], Gemini CLI's in its settings beside its hooks.
/// The `mcpServers` entry has the same shape in both.
///
/// Same promise as [`install`] one file over: the `mcpServers` key is replaced
/// inside the user's own bytes and every other byte is left alone. Somebody
/// else's server declared beside ours survives both installing and removing,
/// which is the whole reason this is not a `serde_json` round-trip.
///
/// # Errors
/// A message naming the problem, when the file is not a JSON object.
pub fn install_mcp(
    config: Option<&str>,
    file: &str,
    command: &str,
) -> Result<(String, Outcome), String> {
    let mut root = parse_as(config, file)?;
    let servers = object_at_in(&mut root, "mcpServers", file)?;

    // Recognised by name rather than by contents, so a user who added an `env`
    // block or changed the command keeps their edit through an upgrade. The
    // alternative -- overwriting whatever is there -- is a tool editing a file
    // it does not own.
    if servers.contains_key(MCP_SERVER) {
        return Ok((
            config.map_or_else(|| render(&root), str::to_owned),
            Outcome::AlreadyInstalled,
        ));
    }

    servers.insert(
        MCP_SERVER.to_owned(),
        json!({ "command": command, "args": ["mcp"] }),
    );

    Ok((written(config, &root, "mcpServers"), Outcome::Installed))
}

/// Takes archwarden's MCP server back out, leaving everything else alone.
///
/// # Errors
/// A message naming the problem, when the file is not a JSON object.
pub fn remove_mcp(config: Option<&str>, file: &str) -> Result<(String, Outcome), String> {
    let mut root = parse_as(config, file)?;

    let Some(servers) = root.get_mut("mcpServers").and_then(Value::as_object_mut) else {
        return Ok((
            config.map_or_else(|| render(&root), str::to_owned),
            Outcome::NotInstalled,
        ));
    };

    if servers.remove(MCP_SERVER).is_none() {
        return Ok((
            config.map_or_else(|| render(&root), str::to_owned),
            Outcome::NotInstalled,
        ));
    }

    // `"mcpServers": {}` left behind is litter in someone else's file.
    if servers.is_empty() {
        root.remove("mcpServers");
    }

    Ok((written(config, &root, "mcpServers"), Outcome::Removed))
}

/// Where Antigravity reads a workspace's MCP servers from.
pub const ANTIGRAVITY_MCP_CONFIG: &str = ".agents/mcp_config.json";

/// The name archwarden's hook goes under in Antigravity's `hooks.json`, and what
/// it is recognised by.
///
/// Antigravity names each hook at the top of the file, with its events under
/// the name, so the entry is ours by its key rather than by its command -- and a
/// user who changed the command or a timeout keeps the edit through a reinstall.
pub const ANTIGRAVITY_HOOK: &str = "archwarden";

/// Adds archwarden's hook to Antigravity's `hooks.json`, or reports it was
/// already there.
///
/// Two events, not three. `PreToolUse` matched to the tools that write, and
/// `SessionStart`, whose handlers sit directly under the event with no matcher.
/// No `Stop`: Antigravity's can only send the agent back to work, and this
/// reports at the end of a turn rather than keeping the agent going. Decision 44.
///
/// # Errors
/// A message naming the problem, when the file is not a JSON object.
pub fn install_antigravity(
    settings: Option<&str>,
    command: &str,
) -> Result<(String, Outcome), String> {
    let protocol = crate::command::Harness::Antigravity.protocol();
    let mut root = parse_as(settings, protocol.settings)?;
    if root.contains_key(ANTIGRAVITY_HOOK) {
        return Ok((
            settings.map_or_else(|| render(&root), str::to_owned),
            Outcome::AlreadyInstalled,
        ));
    }
    let handler = json!({ "type": "command", "command": command });
    root.insert(
        ANTIGRAVITY_HOOK.to_owned(),
        json!({
            protocol.before_write: [{ "matcher": protocol.writers, "hooks": [handler.clone()] }],
            protocol.session: [handler],
        }),
    );
    Ok((
        written(settings, &root, ANTIGRAVITY_HOOK),
        Outcome::Installed,
    ))
}

/// Takes archwarden's hook back out of Antigravity's `hooks.json`.
///
/// # Errors
/// A message naming the problem, when the file is not a JSON object.
pub fn remove_antigravity(settings: Option<&str>) -> Result<(String, Outcome), String> {
    let protocol = crate::command::Harness::Antigravity.protocol();
    let mut root = parse_as(settings, protocol.settings)?;
    if root.remove(ANTIGRAVITY_HOOK).is_none() {
        return Ok((
            settings.map_or_else(|| render(&root), str::to_owned),
            Outcome::NotInstalled,
        ));
    }
    Ok((written(settings, &root, ANTIGRAVITY_HOOK), Outcome::Removed))
}

/// The file archwarden's agent instructions are in, and that a harness has to
/// be told to read.
pub const AGENTS_FILE: &str = "AGENTS.md";

/// The context file Gemini CLI reads when its settings name none.
const GEMINI_CONTEXT: &str = "GEMINI.md";

/// Adds [`AGENTS_FILE`] to Gemini CLI's `context.fileName`, or reports it was
/// already there.
///
/// Gemini CLI reads `GEMINI.md` and nothing else unless told otherwise, so the
/// instructions archwarden keeps in `AGENTS.md` -- what to ask before writing,
/// and why a write was refused -- never reach a Gemini session without this.
/// Naming a list replaces the default rather than adding to it, so a settings
/// file with no list gets both names: dropping `GEMINI.md` would be this
/// installer taking away a file the project may already have.
///
/// A string becomes a list with ours after it, and a list gains ours at the end;
/// the names someone chose stay, in their order.
///
/// # Errors
/// A message naming the problem, when the file is not a JSON object, or
/// `context` or its `fileName` is a shape that is not one of those.
pub fn install_context(settings: Option<&str>, file: &str) -> Result<(String, Outcome), String> {
    let mut root = parse_as(settings, file)?;
    let context = object_at_in(&mut root, "context", file)?;
    let mut names = match context.remove("fileName") {
        None => vec![json!(GEMINI_CONTEXT)],
        Some(Value::String(name)) => vec![Value::String(name)],
        Some(Value::Array(names)) => names,
        Some(_) => {
            return Err(format!(
                "`context.fileName` in `{file}` is neither a name nor a list of names"
            ));
        }
    };
    if names.iter().any(|name| name.as_str() == Some(AGENTS_FILE)) {
        return Ok((
            settings.map_or_else(|| render(&root), str::to_owned),
            Outcome::AlreadyInstalled,
        ));
    }
    names.push(json!(AGENTS_FILE));
    context.insert("fileName".to_owned(), Value::Array(names));
    Ok((written(settings, &root, "context"), Outcome::Installed))
}

/// Takes archwarden's hooks back out of one harness's settings, leaving
/// everything else alone.
///
/// # Errors
/// A message naming the problem, when the file is not a JSON object.
pub fn remove(protocol: Protocol, settings: Option<&str>) -> Result<(String, Outcome), String> {
    let mut root = parse_as(settings, protocol.settings)?;

    let Some(hooks) = root.get_mut("hooks").and_then(Value::as_object_mut) else {
        return Ok((
            settings.map_or_else(|| render(&root), str::to_owned),
            Outcome::NotInstalled,
        ));
    };

    // Both events, because install writes both. Taking one and leaving the
    // other would report "removed" while a hook of ours kept running -- the
    // uninstall equivalent of a gate that says it is on and is not.
    let removed = [protocol.before_write, protocol.turn_over, protocol.session]
        .into_iter()
        .filter(|event| take_ours_from(protocol, hooks, event))
        .count();

    if removed == 0 {
        return Ok((
            settings.map_or_else(|| render(&root), str::to_owned),
            Outcome::NotInstalled,
        ));
    }

    // `"hooks": {}` left behind is litter in someone else's file.
    if hooks.is_empty() {
        root.remove("hooks");
    }

    Ok((written(settings, &root, "hooks"), Outcome::Removed))
}

/// Takes our entry out of one event's list, and says whether there was one.
///
/// Removes the list itself when it empties: leaving `"PreToolUse": []` behind
/// is litter, and a reader cannot tell it from a list somebody meant to fill.
fn take_ours_from(protocol: Protocol, hooks: &mut Map<String, Value>, event: &str) -> bool {
    let Some(entries) = hooks.get_mut(event).and_then(Value::as_array_mut) else {
        return false;
    };

    let before = entries.len();
    entries.retain(|entry| !has_our_command(protocol, entry));
    if entries.len() == before {
        return false;
    }

    if entries.is_empty() {
        hooks.remove(event);
    }
    true
}

/// Adds our entry to one event's list when it is not already there, and says
/// whether it did.
///
/// `matcher` is `None` for `Stop`, which fires once per turn and has nothing to
/// match on.
fn add_entry(
    protocol: Protocol,
    root: &mut Map<String, Value>,
    event: &str,
    matcher: Option<&str>,
    command: &str,
) -> Result<bool, String> {
    let hooks = object_at_in(root, "hooks", protocol.settings)?;
    let entries = array_at(hooks, event, protocol.settings)?;

    if entries.iter().any(|entry| has_our_command(protocol, entry)) {
        return Ok(false);
    }

    let mut entry = json!({ "hooks": [{ "type": "command", "command": command }] });
    if let (Some(matcher), Some(object)) = (matcher, entry.as_object_mut()) {
        object.insert("matcher".to_owned(), Value::String(matcher.to_owned()));
    }
    entries.push(entry);
    Ok(true)
}

/// Whether an entry is one archwarden installed.
///
/// Matched on the command rather than on the whole block, so a user who
/// changed the matcher or added a timeout keeps their edit through an
/// upgrade instead of getting a second copy.
fn has_our_command(protocol: Protocol, entry: &Value) -> bool {
    let ours = ours(protocol);
    entry
        .get("hooks")
        .and_then(Value::as_array)
        .is_some_and(|hooks| {
            hooks.iter().any(|hook| {
                hook.get("command")
                    .and_then(Value::as_str)
                    .is_some_and(|command| command.contains(&ours))
            })
        })
}

/// Reads a settings file into an object, naming `file` when it is not one.
///
/// The name is in the message because a user told "it is not a JSON object"
/// about an unnamed file has two candidates to go and look at.
fn parse_as(settings: Option<&str>, file: &str) -> Result<Map<String, Value>, String> {
    let Some(settings) = settings else {
        return Ok(Map::new());
    };
    // An empty file is a file someone created and left; treating it as `{}` is
    // kinder than refusing to install because of a stray `touch`.
    if settings.trim().is_empty() {
        return Ok(Map::new());
    }

    match serde_json::from_str::<Value>(settings) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(format!("`{file}` is not a JSON object")),
        Err(error) => Err(format!("`{file}` is not valid JSON: {error}")),
    }
}

fn object_at_in<'a>(
    root: &'a mut Map<String, Value>,
    key: &str,
    file: &str,
) -> Result<&'a mut Map<String, Value>, String> {
    let slot = root.entry(key.to_owned()).or_insert_with(|| json!({}));
    slot.as_object_mut()
        .ok_or_else(|| format!("`{key}` in `{file}` is not an object"))
}

fn array_at<'a>(
    parent: &'a mut Map<String, Value>,
    key: &str,
    file: &str,
) -> Result<&'a mut Vec<Value>, String> {
    let slot = parent.entry(key.to_owned()).or_insert_with(|| json!([]));
    slot.as_array_mut()
        .ok_or_else(|| format!("`hooks.{key}` in `{file}` is not an array"))
}

/// The contents to write: the user's file with one key changed, when that is
/// possible, and a fresh rendering when it is not.
///
/// A file that did not exist has no formatting to keep, so it is rendered. A
/// file that does gets [`weave`], and falls back to rendering only if the text
/// turns out to be a shape that cannot be edited in place — which loses the
/// user's layout and is still better than refusing to install.
fn written(settings: Option<&str>, root: &Map<String, Value>, key: &str) -> String {
    let Some(source) = settings.filter(|text| !text.trim().is_empty()) else {
        return render(root);
    };

    weave(source, key, root.get(key)).unwrap_or_else(|| render(root))
}

/// Puts `hooks` back into the user's own text, touching nothing else.
///
/// `render` produces valid JSON and *a different file*: a serialiser has no
/// idea which blank lines were load-bearing. One repository groups about 180
/// permission entries into sections that way, and adding a hook re-flowed the
/// lot — a diff nobody can review, in a file a team maintains by hand.
///
/// So the whole document is left as bytes and only the `hooks` value is
/// replaced. `None` removes the key.
///
/// Returns `None` when the text is not a shape this can edit safely, and the
/// caller falls back to rendering the whole document — which is worse and
/// still correct.
fn weave(source: &str, key: &str, hooks: Option<&Value>) -> Option<String> {
    let parsed = jsonc_parser::parse_to_ast(
        source,
        &jsonc_parser::CollectOptions::default(),
        &jsonc_parser::ParseOptions::default(),
    )
    .ok()?;

    let jsonc_parser::ast::Value::Object(root) = parsed.value.as_ref()? else {
        return None;
    };
    let existing = root
        .properties
        .iter()
        .find(|property| property.name.as_str() == key);

    match (existing, hooks) {
        (Some(property), Some(value)) => {
            let range = value_range(&property.value);
            let indent = indent_of(source, property.range.start);
            let mut edited = String::with_capacity(source.len());
            edited.push_str(source.get(..range.0)?);
            edited.push_str(&reindented(value, &indent));
            edited.push_str(source.get(range.1..)?);
            Some(edited)
        }

        // The key goes away, and so does the comma that joined it to its
        // neighbour — otherwise the file is left with `,,` or a trailing one.
        (Some(property), None) => {
            let (start, end) = swallow_comma(source, property.range.start, property.range.end)?;
            let mut edited = String::with_capacity(source.len());
            edited.push_str(source.get(..start)?);
            edited.push_str(source.get(end..)?);
            Some(edited)
        }

        (None, Some(value)) => {
            // Before the closing brace, so the keys the user put first stay
            // first. A new key at the end is the smallest possible diff.
            let close = source.get(..root.range.end)?.rfind('}')?;
            let body = source.get(..close)?;
            let indent = root.properties.first().map_or_else(
                || "  ".to_owned(),
                |first| indent_of(source, first.range.start),
            );

            let trimmed = body.trim_end();
            let separator = if root.properties.is_empty() { "" } else { "," };
            let mut edited = String::with_capacity(source.len() + 64);
            edited.push_str(trimmed);
            edited.push_str(separator);
            edited.push('\n');
            edited.push_str(&indent);
            edited.push('"');
            edited.push_str(key);
            edited.push_str("\": ");
            edited.push_str(&reindented(value, &indent));
            edited.push('\n');
            edited.push_str(source.get(close..)?);
            Some(edited)
        }

        (None, None) => Some(source.to_owned()),
    }
}

/// The byte range of a value node.
fn value_range(node: &jsonc_parser::ast::Value<'_>) -> (usize, usize) {
    use jsonc_parser::ast::Value as Node;
    let range = match node {
        Node::StringLit(literal) => literal.range,
        Node::NumberLit(literal) => literal.range,
        Node::BooleanLit(literal) => literal.range,
        Node::Object(object) => object.range,
        Node::Array(array) => array.range,
        Node::NullKeyword(keyword) => keyword.range,
    };
    (range.start, range.end)
}

/// The whitespace at the start of the line `offset` falls on.
///
/// The file's own indentation, whatever it is: a serialiser's two spaces would
/// be one more thing changed without being asked.
fn indent_of(source: &str, offset: usize) -> String {
    let line_start = source
        .get(..offset)
        .and_then(|before| before.rfind('\n').map(|index| index + 1))
        .unwrap_or(0);

    source
        .get(line_start..offset)
        .unwrap_or_default()
        .chars()
        .take_while(|character| character.is_whitespace())
        .collect()
}

/// The value, pretty-printed and shifted to sit at `indent`.
///
/// `to_string_pretty` writes as if the value were the whole document, so every
/// line after the first needs the surrounding depth added back.
fn reindented(value: &Value, indent: &str) -> String {
    let rendered = serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_owned());

    rendered
        .lines()
        .enumerate()
        .map(|(n, line)| {
            if n == 0 || line.is_empty() {
                line.to_owned()
            } else {
                format!("{indent}{line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Widens a property's range to take the comma that attached it, and the blank
/// line space it sat on.
///
/// The comma after it when there is one, the comma before it otherwise — a
/// last property has its comma on the left.
fn swallow_comma(source: &str, start: usize, end: usize) -> Option<(usize, usize)> {
    let after = source.get(end..)?;
    let trailing = after.len() - after.trim_start().len();
    if after.trim_start().starts_with(',') {
        let mut cut = end + trailing + 1;
        // And the newline it ended, so no blank line is left behind.
        if source.get(cut..)?.starts_with('\n') {
            cut += 1;
        }
        // From the start of the line only when the property has the line to
        // itself. In a document on one line, the start of the line is the
        // opening brace and every property before this one -- cutting from
        // there left `"b":2}` for `{"hooks":…,"b":2}`, which is not JSON.
        let line = line_start_of(source, start);
        let from = if source.get(line..start)?.trim().is_empty() {
            line
        } else {
            start
        };
        return Some((from, cut));
    }

    let before = source.get(..start)?;
    let comma = before.rfind(',')?;
    // Only if nothing but whitespace stands between: a comma further back
    // belongs to a different property.
    if !before.get(comma + 1..)?.trim().is_empty() {
        return None;
    }
    Some((comma, end))
}

/// Where the line containing `offset` begins.
///
/// Zero when there is no newline before it, not `offset`: a property on the
/// first line of a single-line file starts its line at the beginning of the
/// file. The wrong fallback was here until mutation testing pointed out that
/// nothing said what this should return.
fn line_start_of(source: &str, offset: usize) -> usize {
    source
        .get(..offset)
        .and_then(|before| before.rfind('\n').map(|index| index + 1))
        .unwrap_or(0)
}

/// Two-space JSON with a trailing newline, which is what the file already
/// looks like and what an editor will not immediately reformat.
fn render(root: &Map<String, Value>) -> String {
    let mut rendered =
        serde_json::to_string_pretty(&Value::Object(root.clone())).unwrap_or_else(|_| "{}".into());
    rendered.push('\n');
    rendered
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::command::Harness;

    /// Claude Code's vocabulary, as these tests were written against it.
    fn claude() -> crate::hook::Protocol {
        Harness::ClaudeCode.protocol()
    }

    /// What Claude Code's entry is recognised by.
    const HOOK_COMMAND: &str = "archwarden hook claude-code";
    /// The tools that write in Claude Code.
    const MATCHER: &str = "Write|Edit|MultiEdit";
    /// Claude Code's pre-write event.
    const EVENT: &str = "PreToolUse";

    fn installed(settings: Option<&str>) -> String {
        install(claude(), settings, HOOK_COMMAND)
            .expect("installs")
            .0
    }

    /// A directory holding whatever entries the case needs.
    fn project(entries: &[&str]) -> (tempfile::TempDir, camino::Utf8PathBuf) {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .expect("temp path is UTF-8");
        for entry in entries {
            let path = root.join(entry);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("create");
            }
            std::fs::write(path, "{}").expect("write");
        }
        (dir, root)
    }

    /// The bug this replaces: as a dev dependency archwarden is in
    /// `node_modules/.bin`, which is on the PATH of a `package.json` script
    /// and of nothing else. A harness runs the hook as its own process, so a
    /// bare `archwarden` is a command that does not exist.
    #[test]
    fn a_node_project_gets_a_command_that_resolves() {
        let (_guard, root) = project(&["package.json"]);

        assert_eq!(
            hook_command(&root, claude()),
            "npx archwarden hook claude-code"
        );
    }

    /// Without a `package.json` there is no `node_modules/.bin` to reach, so
    /// the binary came from a release archive and is on the PATH already.
    /// Prefixing `npx` there would ask npm to fetch a package this user never
    /// installed.
    #[test]
    fn a_project_with_no_package_json_calls_the_binary_directly() {
        let (_guard, root) = project(&[]);

        assert_eq!(hook_command(&root, claude()), HOOK_COMMAND);
    }

    /// An installed archwarden is called where it is, not through `npx`.
    ///
    /// `npx` was chosen when the only alternatives were a bare command that
    /// does not resolve and an absolute path that names one machine. The
    /// installed binary is a third answer and a better one wherever it exists:
    /// the path is relative, so it survives being committed; it starts a
    /// process instead of a package manager; and it cannot reach the registry.
    ///
    /// That last one is the reason to prefer it rather than merely allow it.
    /// `npx archwarden` with nothing installed locally *fetches* archwarden —
    /// so a hook whose dev dependency was dropped keeps working, quietly, at a
    /// version nobody chose.
    #[test]
    fn an_installed_binary_is_called_where_it_lives() {
        let (_guard, root) = project(&["package.json", "node_modules/.bin/archwarden"]);

        assert_eq!(
            hook_command(&root, claude()),
            "./node_modules/.bin/archwarden hook claude-code"
        );
    }

    /// A `package.json` with nothing installed yet still gets `npx`: the
    /// dependency may arrive later, and `npx` finds it then. This is the case
    /// the previous rule was written for and it keeps its answer.
    #[test]
    fn a_node_project_with_nothing_installed_still_gets_npx() {
        let (_guard, root) = project(&["package.json"]);

        assert_eq!(
            hook_command(&root, claude()),
            "npx archwarden hook claude-code"
        );
    }

    /// Both forms have to be recognised as ours, or the next `install-hooks`
    /// adds a second entry and every write is checked twice.
    #[test]
    fn every_form_of_the_command_is_recognised_as_ours() {
        for command in [
            HOOK_COMMAND,
            "npx archwarden hook claude-code",
            "pnpm exec archwarden hook claude-code",
            "./node_modules/.bin/archwarden hook claude-code",
        ] {
            let settings = format!(
                r#"{{"hooks":{{
                    "PreToolUse":[{{"matcher":"Write","hooks":[
                        {{"type":"command","command":"{command}"}}]}}],
                    "Stop":[{{"hooks":[
                        {{"type":"command","command":"{command}"}}]}}],
                    "SessionStart":[{{"hooks":[
                        {{"type":"command","command":"{command}"}}]}}]}}}}"#
            );

            let (_, outcome) = install(claude(), Some(&settings), HOOK_COMMAND).expect("installs");
            assert_eq!(outcome, Outcome::AlreadyInstalled, "{command}");

            let (_, outcome) = remove(claude(), Some(&settings)).expect("removes");
            assert_eq!(outcome, Outcome::Removed, "{command}");
        }
    }

    /// What `install` writes is what it was handed. The probe decides the
    /// form; this module does not second-guess it.
    #[test]
    fn the_command_handed_in_is_the_command_written() {
        let (written, _) =
            install(claude(), None, "npx archwarden hook claude-code").expect("installs");

        assert_eq!(
            entries(&written)[0]["hooks"][0]["command"],
            "npx archwarden hook claude-code"
        );
    }

    fn entries(settings: &str) -> Vec<Value> {
        let root: Value = serde_json::from_str(settings).expect("valid JSON");
        root["hooks"][EVENT].as_array().cloned().unwrap_or_default()
    }

    /// The file's own indentation, not a serialiser's.
    ///
    /// Every one of these offsets edits a file somebody maintains by hand, and
    /// an off-by-one in them writes a `settings.json` that is subtly not what
    /// they had. Mutation testing asked for these by name: seventeen arithmetic
    /// and boundary mutants lived through the end-to-end tests, which assert
    /// what *survives* the edit and never look at the shape of what is added.
    #[test]
    fn the_indent_is_the_one_on_that_line() {
        assert_eq!(indent_of("{\n    \"a\": 1\n}", 6), "    ");
        assert_eq!(indent_of("{\n\t\"a\": 1\n}", 3), "\t");
        assert_eq!(indent_of("{\"a\": 1}", 1), "", "no line to indent from");
        assert_eq!(
            indent_of("{\n  \"a\": 1\n}", 4),
            "  ",
            "the newline itself is not indentation"
        );
    }

    /// A value is printed as if it were the whole document, so every line after
    /// the first needs the surrounding depth added back — and only those.
    #[test]
    fn a_value_is_shifted_to_the_depth_it_sits_at() {
        let value = json!({ "a": [1] });

        assert_eq!(
            reindented(&value, "  "),
            "{\n    \"a\": [\n      1\n    ]\n  }",
            "the first line is already in place and the rest are not"
        );
        assert_eq!(
            reindented(&json!({}), "    "),
            "{}",
            "a single line needs nothing"
        );
    }

    /// Where the line containing an offset begins.
    #[test]
    fn a_line_starts_after_the_newline_before_it() {
        assert_eq!(line_start_of("ab\ncd", 4), 3);
        assert_eq!(line_start_of("ab\ncd", 3), 3, "at the start of the line");
        assert_eq!(line_start_of("abcd", 2), 0, "the first line starts at zero");
    }

    /// The comma that joined the key to its neighbour goes with it.
    ///
    /// Leaving it produces `,,` or a trailing comma — either of which turns the
    /// user's settings file into something that will not parse, from a command
    /// whose whole promise is to leave it alone.
    #[test]
    fn removing_a_key_takes_the_comma_that_attached_it() {
        // `"a": 1, "b": 2` — taking `"a"` takes the comma after it.
        let source = "{\n  \"a\": 1,\n  \"b\": 2\n}";
        let (start, end) = swallow_comma(source, 4, 10).expect("range");
        assert_eq!(&source[start..end], "  \"a\": 1,\n");

        // A last property has its comma on the left.
        let (start, end) = swallow_comma(source, 14, 20).expect("range");
        assert_eq!(&source[start..end], ",\n  \"b\": 2");
    }

    /// A lone property has no comma either side, and nothing to swallow.
    #[test]
    fn removing_the_only_key_swallows_no_comma() {
        let source = "{\n  \"a\": 1\n}";
        assert_eq!(swallow_comma(source, 4, 10), None);
    }

    /// JSON allows whitespace before a comma, and somebody's file has it.
    ///
    /// The distance from the end of the value to the comma is counted, and
    /// every test above had that distance be zero — so the counting was
    /// exercised and never checked. Mutation testing is what noticed: two
    /// arithmetic mutants lived because `0` is `0` however you compute it.
    #[test]
    fn a_comma_set_apart_from_its_value_is_still_its_comma() {
        let source = "{\n  \"a\": 1  ,\n  \"b\": 2\n}";
        let (start, end) = swallow_comma(source, 4, 10).expect("range");
        assert_eq!(&source[start..end], "  \"a\": 1  ,\n");

        // And across a line break, which is a formatting nobody writes by hand
        // and a serialiser somewhere certainly does.
        let source = "{\n  \"a\": 1\n  ,\n  \"b\": 2\n}";
        let (start, end) = swallow_comma(source, 4, 10).expect("range");
        assert_eq!(&source[start..end], "  \"a\": 1\n  ,\n");
    }

    /// The added block sits at the depth the file's other keys sit at.
    ///
    /// Its *internal* nesting stays two-space, which is what a JSON serialiser
    /// and Claude Code both write. Re-flowing the new block into a file's own
    /// indent unit would be nicer and is not what this promises: the promise is
    /// that nothing already in the file moves.
    #[test]
    fn the_added_block_sits_at_the_files_own_depth() {
        let theirs = "{\n    \"model\": \"opus\"\n}";

        let written = installed(Some(theirs));

        assert!(
            written.contains("\n    \"hooks\": {"),
            "the key was not written at the depth its neighbours sit at:\n{written}"
        );
        assert!(
            written.contains("\n      \"PreToolUse\""),
            "the block's contents are not inside it:\n{written}"
        );
        assert!(
            written.contains("\n    \"model\": \"opus\","),
            "the key that was already there moved:\n{written}"
        );
    }

    /// The first install, into a project that has no settings file at all.
    #[test]
    fn installing_into_nothing_creates_the_hook() {
        let (written, outcome) = install(claude(), None, HOOK_COMMAND).expect("installs");

        assert_eq!(outcome, Outcome::Installed);
        let hooks = entries(&written);
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0]["matcher"], MATCHER);
        assert_eq!(hooks[0]["hooks"][0]["type"], "command");
        assert_eq!(hooks[0]["hooks"][0]["command"], HOOK_COMMAND);
    }

    /// Idempotence, which the doc asks for by name: a second run must not
    /// leave two copies for the harness to run twice.
    #[test]
    fn installing_twice_changes_nothing() {
        let once = installed(None);
        let (twice, outcome) = install(claude(), Some(&once), HOOK_COMMAND).expect("installs");

        assert_eq!(outcome, Outcome::AlreadyInstalled);
        assert_eq!(twice, once, "byte-identical");
        assert_eq!(entries(&twice).len(), 1);
    }

    /// Every byte outside the `hooks` key is the byte the user wrote.
    ///
    /// Round-tripping the file through a serialiser produced valid JSON that
    /// was not their file: it dropped the blank lines grouping ~180 permission
    /// entries into readable sections, and re-indented whatever they had. A
    /// tool that reformats a hand-maintained file to add one entry is a tool
    /// whose diff nobody can review.
    ///
    /// Asserted on the text rather than on the parsed value, because a parsed
    /// value is exactly what cannot see the difference.
    #[test]
    fn nothing_outside_the_hooks_key_is_rewritten() {
        let theirs = "{\n  \"permissions\": {\n    \"allow\": [\n      \
             \"Bash(ls:*)\",\n\n      \"Bash(cat:*)\",\n\n\n      \"Read(//tmp/**)\"\n    ],\n\n\
             \n    \"deny\": [\"Bash(npx:*)\"]\n  },\n\n  \"model\":\"opus\"\n}";

        let written = installed(Some(theirs));

        let (before, _) = theirs.split_once("\n\n  \"model\"").expect("split");
        assert!(
            written.starts_with(before),
            "the text before `hooks` changed:\n{written}"
        );
        assert!(
            written.contains("\"Bash(ls:*)\",\n\n      \"Bash(cat:*)\",\n\n\n      \"Read"),
            "the blank lines grouping the entries were dropped:\n{written}"
        );
        assert!(
            written.contains("\"model\":\"opus\""),
            "a key the user wrote unspaced was reformatted:\n{written}"
        );
        assert_eq!(entries(&written).len(), 1, "and ours was added");
    }

    /// Taking it back out leaves the file as it was found, too.
    #[test]
    fn removing_leaves_the_rest_of_the_file_alone() {
        let theirs = "{\n  \"permissions\": {\n    \"allow\": [\n      \"Bash(ls:*)\",\n\n      \
             \"Bash(cat:*)\"\n    ]\n  },\n  \"model\":\"opus\"\n}";

        let installed_text = installed(Some(theirs));
        let (removed, outcome) = remove(claude(), Some(&installed_text)).expect("removes");

        assert_eq!(outcome, Outcome::Removed);
        assert!(
            removed.contains("\"Bash(ls:*)\",\n\n      \"Bash(cat:*)\""),
            "the blank line was dropped on the way out:\n{removed}"
        );
        assert!(
            removed.contains("\"model\":\"opus\""),
            "a key the user wrote unspaced was reformatted:\n{removed}"
        );
        assert!(
            !removed.contains("archwarden"),
            "our entry is still there:\n{removed}"
        );
    }

    /// The file belongs to the user. Their other settings, their other hooks,
    /// and the order they wrote their keys in all survive.
    #[test]
    fn everything_the_user_wrote_survives() {
        let theirs = r#"{
  "model": "opus",
  "hooks": {
    "SessionStart": [
      {
        "matcher": "",
        "hooks": [{ "type": "command", "command": "their-tool session-start" }]
      }
    ]
  },
  "env": { "ZZZ": "1", "AAA": "2" }
}"#;

        let written = installed(Some(theirs));
        let root: Value = serde_json::from_str(&written).expect("valid JSON");

        assert_eq!(root["model"], "opus");
        assert_eq!(
            root["hooks"]["SessionStart"][0]["hooks"][0]["command"],
            "their-tool session-start"
        );
        assert_eq!(entries(&written).len(), 1, "ours was added");

        // `preserve_order` is why this holds. Without it a round-trip
        // alphabetises every object, which is a large diff in a file the user
        // did not ask us to reformat.
        let keys: Vec<_> = root.as_object().expect("object").keys().collect();
        assert_eq!(keys, ["model", "hooks", "env"]);
        let env: Vec<_> = root["env"].as_object().expect("object").keys().collect();
        assert_eq!(env, ["ZZZ", "AAA"]);
    }

    /// A `PreToolUse` hook the user already had is left alone, and ours joins
    /// it rather than replacing it.
    #[test]
    fn an_existing_pre_tool_use_hook_is_kept() {
        let theirs = r#"{"hooks":{"PreToolUse":[
            {"matcher":"Bash","hooks":[{"type":"command","command":"their-guard"}]}]}}"#;

        let written = installed(Some(theirs));
        let hooks = entries(&written);

        assert_eq!(hooks.len(), 2);
        assert_eq!(hooks[0]["hooks"][0]["command"], "their-guard");
        assert_eq!(hooks[1]["hooks"][0]["command"], HOOK_COMMAND);
    }

    /// A user who narrowed the matcher or added a timeout keeps their edit
    /// through a re-run. Recognising our entry by the command rather than by
    /// the whole block is what makes that work.
    #[test]
    fn a_users_edit_to_our_entry_is_not_undone() {
        let edited = r#"{"hooks":{
            "PreToolUse":[{"matcher":"Write","hooks":[
                {"type":"command","command":"archwarden hook claude-code","timeout":5}]}],
            "Stop":[{"hooks":[
                {"type":"command","command":"archwarden hook claude-code"}]}],
            "SessionStart":[{"hooks":[
                {"type":"command","command":"archwarden hook claude-code"}]}]}}"#;

        let (written, outcome) = install(claude(), Some(edited), HOOK_COMMAND).expect("installs");

        assert_eq!(outcome, Outcome::AlreadyInstalled);
        let hooks = entries(&written);
        assert_eq!(hooks.len(), 1, "not duplicated");
        assert_eq!(
            hooks[0]["matcher"], "Write",
            "their narrower matcher stands"
        );
        assert_eq!(hooks[0]["hooks"][0]["timeout"], 5, "their timeout stands");
    }

    /// Uninstall takes ours out and leaves theirs.
    #[test]
    fn removing_takes_only_our_entry() {
        let theirs = r#"{"hooks":{"PreToolUse":[
            {"matcher":"Bash","hooks":[{"type":"command","command":"their-guard"}]}]}}"#;
        let both = installed(Some(theirs));

        let (written, outcome) = remove(claude(), Some(&both)).expect("removes");

        assert_eq!(outcome, Outcome::Removed);
        let hooks = entries(&written);
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0]["hooks"][0]["command"], "their-guard");
    }

    /// Removing the last one takes the empty scaffolding with it. Leaving
    /// `"PreToolUse": []` behind is litter in someone else's file.
    #[test]
    fn removing_the_last_hook_leaves_no_empty_husk() {
        let only_ours = installed(None);
        let (written, outcome) = remove(claude(), Some(&only_ours)).expect("removes");

        assert_eq!(outcome, Outcome::Removed);
        assert_eq!(written.trim(), "{}", "{written}");
    }

    /// Removing what is not there is not an error, so `--remove` is safe to
    /// run twice and safe to put in a teardown script.
    #[test]
    fn removing_what_is_not_there_is_not_a_failure() {
        for settings in [
            None,
            Some("{}"),
            Some(r#"{"model":"opus"}"#),
            Some(r#"{"hooks":{}}"#),
            Some(r#"{"hooks":{"PreToolUse":[]}}"#),
            Some(r#"{"hooks":{"SessionStart":[{"hooks":[{"command":"x"}]}]}}"#),
        ] {
            let (_, outcome) = remove(claude(), settings).expect("does not fail");
            assert_eq!(outcome, Outcome::NotInstalled, "{settings:?}");
        }
    }

    /// A settings file that is not a JSON object is refused rather than
    /// overwritten. Replacing a file we cannot read would destroy work.
    #[test]
    fn a_settings_file_we_cannot_read_is_refused() {
        assert_eq!(
            install(claude(), Some("[1, 2]"), HOOK_COMMAND).expect_err("not an object"),
            "`.claude/settings.json` is not a JSON object"
        );
        assert!(
            install(claude(), Some("{ oops"), HOOK_COMMAND)
                .expect_err("not JSON")
                .contains("is not valid JSON"),
        );
    }

    /// A `hooks` key of the wrong shape is named rather than replaced, for the
    /// same reason.
    #[test]
    fn a_hooks_key_of_the_wrong_shape_is_named() {
        assert_eq!(
            install(claude(), Some(r#"{"hooks":"none"}"#), HOOK_COMMAND)
                .expect_err("not an object"),
            "`hooks` in `.claude/settings.json` is not an object"
        );
        assert_eq!(
            install(
                claude(),
                Some(r#"{"hooks":{"PreToolUse":{}}}"#),
                HOOK_COMMAND
            )
            .expect_err("not an array"),
            "`hooks.PreToolUse` in `.claude/settings.json` is not an array"
        );
    }

    /// An empty file is one someone created and left. Refusing to install
    /// because of a stray `touch` would be unkind.
    #[test]
    fn an_empty_file_is_treated_as_empty_settings() {
        let (written, outcome) = install(claude(), Some("   \n"), HOOK_COMMAND).expect("installs");

        assert_eq!(outcome, Outcome::Installed);
        assert_eq!(entries(&written).len(), 1);
    }

    /// The file ends with a newline, like every other file in a repository.
    #[test]
    fn the_written_file_ends_with_a_newline() {
        assert!(installed(None).ends_with("}\n"));
    }

    /// The matcher covers the tools that write files, and only those. A hook
    /// on every tool would run archwarden on `Bash` and `Read` for nothing.
    #[test]
    fn the_matcher_covers_the_writing_tools() {
        for tool in ["Write", "Edit", "MultiEdit"] {
            assert!(MATCHER.contains(tool), "{tool} is a writing tool");
        }
        assert!(
            !MATCHER.contains("Bash"),
            "a hook on Bash would run for nothing"
        );
    }
    /// Install writes both events, and a settings file that already carries
    /// the pre-write hook gains the stop one on the next run.
    ///
    /// Issue #61. The pre-write hook cannot judge a rule about a group of
    /// files, so an upgrade that left the stop entry out would leave that class
    /// unchecked on every machine already using archwarden.
    #[test]
    fn install_writes_both_events() {
        let written = installed(None);
        let root: Value = serde_json::from_str(&written).expect("valid JSON");

        assert_eq!(
            root["hooks"]["PreToolUse"][0]["matcher"], MATCHER,
            "the pre-write entry narrows to the writing tools"
        );
        assert_eq!(
            root["hooks"]["Stop"][0]["hooks"][0]["command"], HOOK_COMMAND,
            "and the stop entry runs the same command"
        );
        assert!(
            root["hooks"]["Stop"][0].get("matcher").is_none(),
            "`Stop` fires once per turn and has nothing to match on"
        );
    }

    /// An existing installation gains the stop hook rather than being told
    /// there is nothing to do.
    #[test]
    fn an_existing_install_gains_the_stop_hook() {
        let old = r#"{"hooks":{"PreToolUse":[{"matcher":"Write|Edit|MultiEdit","hooks":[
            {"type":"command","command":"archwarden hook claude-code"}]}]}}"#;

        let (written, outcome) = install(claude(), Some(old), HOOK_COMMAND).expect("installs");
        let root: Value = serde_json::from_str(&written).expect("valid JSON");

        assert_eq!(outcome, Outcome::Installed, "something was installed");
        assert_eq!(
            root["hooks"]["Stop"][0]["hooks"][0]["command"],
            HOOK_COMMAND
        );
        assert_eq!(
            root["hooks"]["PreToolUse"].as_array().map(Vec::len),
            Some(1),
            "and the one that was there is not duplicated"
        );
    }

    /// Uninstall takes both, or it reports success while one of ours keeps
    /// running — the uninstall shape of a gate that says it is on and is not.
    #[test]
    fn removing_takes_both_events() {
        let written = installed(None);
        let (removed, outcome) = remove(claude(), Some(&written)).expect("removes");

        assert_eq!(outcome, Outcome::Removed);
        assert!(
            !removed.contains("archwarden"),
            "one of ours survived: {removed}"
        );
    }

    /// Each event is decided on its own, and a settings file carrying some of
    /// them gains the rest.
    ///
    /// A shared flag made the pre-write entry get pushed a second time
    /// whenever only the stop one was missing — an entry duplicated is every
    /// write checked twice. The inverse is the one this pins: two of three
    /// present must read as `Installed`, not as `AlreadyInstalled`, or a
    /// project upgrading from a build with fewer events silently never gains
    /// the new one.
    #[test]
    fn a_settings_file_missing_one_event_gains_it_rather_than_reading_as_done() {
        for absent in ["PreToolUse", "Stop", "SessionStart"] {
            let mut hooks = serde_json::Map::new();
            for event in ["PreToolUse", "Stop", "SessionStart"] {
                if event == absent {
                    continue;
                }
                hooks.insert(
                    event.to_owned(),
                    json!([{"hooks":[{"type":"command","command": HOOK_COMMAND}]}]),
                );
            }
            let settings = Value::Object(hooks);
            let settings = format!(r#"{{"hooks":{settings}}}"#);

            let (written, outcome) =
                install(claude(), Some(&settings), HOOK_COMMAND).expect("installs");

            assert_eq!(outcome, Outcome::Installed, "{absent} was missing");
            let parsed: Value = serde_json::from_str(&written).expect("valid JSON");
            assert!(
                parsed["hooks"][absent].is_array(),
                "{absent} was not added back: {written}"
            );
        }
    }

    /// And all three present is the only shape that reads as done.
    #[test]
    fn every_event_present_is_the_only_shape_that_changes_nothing() {
        let settings = format!(
            r#"{{"hooks":{{
                "PreToolUse":[{{"matcher":"Write","hooks":[
                    {{"type":"command","command":"{HOOK_COMMAND}"}}]}}],
                "Stop":[{{"hooks":[
                    {{"type":"command","command":"{HOOK_COMMAND}"}}]}}],
                "SessionStart":[{{"hooks":[
                    {{"type":"command","command":"{HOOK_COMMAND}"}}]}}]}}}}"#
        );

        let (written, outcome) =
            install(claude(), Some(&settings), HOOK_COMMAND).expect("installs");

        assert_eq!(outcome, Outcome::AlreadyInstalled);
        assert_eq!(
            written, settings,
            "unchanged means unchanged, byte for byte"
        );
    }
}

/// Whether the filesystem these two paths are on is a container's.
///
/// # Why the installer cares
///
/// `install-hooks` writes the command that works **where it ran**, and the
/// harness runs it somewhere else. Usually those are the same machine and the
/// question never comes up. In a project whose dependencies live only inside a
/// container — an anonymous volume over `node_modules`, which is how "Docker is
/// the only local dependency" is spelled — they are not: the installer sees
/// `./node_modules/.bin/archwarden` and the harness, on the host, does not.
///
/// The result was a hook that is dead and says nothing, reported as issue #93.
/// Nothing can *fix* that from in here — the installer cannot know what the
/// host can run — but it can stop being silent about the one case it can
/// recognise.
///
/// # What is checked, and what that is worth
///
/// `/.dockerenv` is Docker's own marker. `/proc/1/cgroup` naming a runtime
/// covers podman, containerd and the rest, and is what every other tool reads.
/// Neither is a guarantee: a container can have neither, and this is a
/// **warning** for exactly that reason. It never changes what is installed.
///
/// # Why the paths are arguments
///
/// Because the alternative is a function whose whole body is ambient state,
/// and the only test that could pin it would assert what kind of machine the
/// test is running on — failing for anyone developing in a devcontainer, who
/// is precisely the person this exists for. The caller names the two real
/// paths; everything that decides anything is here, and tested.
#[must_use]
pub fn in_container(marker: &std::path::Path, cgroup: &std::path::Path) -> bool {
    if marker.exists() {
        return true;
    }

    std::fs::read_to_string(cgroup).is_ok_and(|contents| {
        contents.lines().any(|line| {
            line.contains("docker") || line.contains("containerd") || line.contains("lxc")
        })
    })
}

/// Docker's own marker file, which the caller passes to [`in_container`].
pub const CONTAINER_MARKER: &str = "/.dockerenv";

/// Where a runtime names itself, for the ones that write no marker.
pub const CONTAINER_CGROUP: &str = "/proc/1/cgroup";

#[cfg(test)]
mod container_tests {
    use super::in_container;
    use std::path::Path;

    fn scratch() -> tempfile::TempDir {
        tempfile::tempdir().expect("temp dir")
    }

    /// Docker's own marker, which is the cheapest and most common signal.
    #[test]
    fn dockers_marker_file_is_enough_on_its_own() {
        let dir = scratch();
        let marker = dir.path().join(".dockerenv");
        std::fs::write(&marker, "").expect("write");

        assert!(in_container(&marker, Path::new("/nowhere")));
    }

    /// And the runtimes that do not write one are recognised by the cgroup
    /// line every other tool reads.
    #[test]
    fn a_cgroup_naming_a_runtime_is_enough_too() {
        for runtime in ["docker", "containerd", "lxc"] {
            let dir = scratch();
            let cgroup = dir.path().join("cgroup");
            std::fs::write(
                &cgroup,
                format!("0::/system.slice/{runtime}-abc123.scope\n"),
            )
            .expect("write");

            assert!(
                in_container(Path::new("/nowhere"), &cgroup),
                "{runtime} was not recognised"
            );
        }
    }

    /// A machine that is not a container says so. This decides whether a
    /// warning is printed, and one that fired on every host would be a warning
    /// nobody reads.
    #[test]
    fn a_host_is_not_mistaken_for_a_container() {
        let dir = scratch();
        let cgroup = dir.path().join("cgroup");
        std::fs::write(&cgroup, "0::/user.slice/user-1000.slice/session-3.scope\n").expect("write");

        assert!(!in_container(Path::new("/nowhere"), &cgroup));
    }

    /// Neither signal readable is not a container either. A `/proc` this
    /// cannot read is every non-Linux machine there is.
    #[test]
    fn nothing_to_read_is_not_a_container() {
        assert!(!in_container(
            Path::new("/nowhere"),
            Path::new("/nowhere/either")
        ));
    }
}

#[cfg(test)]
mod gemini_tests {
    use super::{AGENTS_FILE, Outcome, install, install_context, install_mcp, ours, remove};
    use crate::command::Harness;
    use serde_json::{Value, json};

    const FILE: &str = ".gemini/settings.json";

    fn gemini() -> crate::hook::Protocol {
        Harness::GeminiCli.protocol()
    }

    fn parsed(text: &str) -> Value {
        serde_json::from_str(text).expect("valid JSON")
    }

    /// Gemini CLI's three events, each with our command, the write one matched to
    /// the two tools that write.
    #[test]
    fn gemini_hooks_go_under_gemini_event_names() {
        let (written, outcome) =
            install(gemini(), None, "npx archwarden hook gemini-cli").expect("installs");
        let root = parsed(&written);

        assert_eq!(outcome, Outcome::Installed);
        assert_eq!(
            root["hooks"]["BeforeTool"][0]["matcher"],
            "write_file|replace"
        );
        assert!(root["hooks"]["AfterAgent"][0].get("matcher").is_none());
        assert!(root["hooks"]["SessionStart"][0].get("matcher").is_none());
        for event in ["BeforeTool", "AfterAgent", "SessionStart"] {
            assert_eq!(
                root["hooks"][event][0]["hooks"][0]["command"], "npx archwarden hook gemini-cli",
                "{event}"
            );
        }
        assert!(
            root["hooks"].get("PreToolUse").is_none(),
            "no Claude Code names"
        );
    }

    /// Each harness recognises its own entry and only its own: a Claude Code
    /// command found in a Gemini settings file is somebody else's, and is
    /// neither counted as installed nor taken out.
    #[test]
    fn a_gemini_install_recognises_only_its_own_entries() {
        let foreign = json!({"hooks":{"BeforeTool":[{"hooks":[
            {"type":"command","command":"archwarden hook claude-code"}]}]}})
        .to_string();

        let (written, outcome) =
            install(gemini(), Some(&foreign), "archwarden hook gemini-cli").expect("installs");
        assert_eq!(outcome, Outcome::Installed);
        assert_eq!(
            parsed(&written)["hooks"]["BeforeTool"]
                .as_array()
                .map(Vec::len),
            Some(2)
        );

        let (kept, outcome) = remove(gemini(), Some(&foreign)).expect("removes");
        assert_eq!(outcome, Outcome::NotInstalled);
        assert_eq!(kept, foreign);
        assert_eq!(ours(gemini()), "archwarden hook gemini-cli");
    }

    /// Installing twice changes nothing, and removing takes out all three.
    #[test]
    fn a_gemini_install_is_idempotent_and_removable() {
        let (once, _) = install(gemini(), None, "archwarden hook gemini-cli").expect("installs");
        let (twice, outcome) =
            install(gemini(), Some(&once), "archwarden hook gemini-cli").expect("installs");
        assert_eq!(outcome, Outcome::AlreadyInstalled);
        assert_eq!(twice, once);

        let (gone, outcome) = remove(gemini(), Some(&once)).expect("removes");
        assert_eq!(outcome, Outcome::Removed);
        assert!(parsed(&gone).get("hooks").is_none(), "{gone}");
    }

    /// The MCP server goes in the same file, under the same `mcpServers` shape,
    /// and a problem names that file.
    #[test]
    fn the_gemini_mcp_server_goes_in_its_settings() {
        let (written, outcome) =
            install_mcp(Some(r#"{"theme":"Default"}"#), FILE, "npx archwarden").expect("installs");
        assert_eq!(outcome, Outcome::Installed);
        assert_eq!(
            parsed(&written)["mcpServers"]["archwarden"],
            json!({"command":"npx archwarden","args":["mcp"]})
        );

        let refused =
            install_mcp(Some(r#"{"mcpServers":[]}"#), FILE, "x").expect_err("not an object");
        assert!(refused.contains(FILE), "{refused}");
    }

    /// No `context.fileName` means Gemini CLI reads `GEMINI.md`. Naming a list
    /// replaces that default, so the list keeps it and adds ours.
    #[test]
    fn no_context_file_name_keeps_gemini_md_and_adds_agents_md() {
        let (written, outcome) = install_context(None, FILE).expect("installs");

        assert_eq!(outcome, Outcome::Installed);
        assert_eq!(
            parsed(&written)["context"]["fileName"],
            json!(["GEMINI.md", AGENTS_FILE])
        );
    }

    /// A single name becomes a list with ours after it, and the rest of
    /// `context` is left as it was.
    #[test]
    fn a_single_context_file_name_becomes_a_list() {
        let settings =
            r#"{"context":{"fileName":"CONTEXT.md","loadMemoryFromIncludeDirectories":true}}"#;
        let (written, outcome) = install_context(Some(settings), FILE).expect("installs");
        let context = &parsed(&written)["context"];

        assert_eq!(outcome, Outcome::Installed);
        assert_eq!(context["fileName"], json!(["CONTEXT.md", AGENTS_FILE]));
        assert_eq!(context["loadMemoryFromIncludeDirectories"], true);
    }

    /// A list gains ours at the end, in the order it was written.
    #[test]
    fn a_context_file_list_gains_agents_md_at_the_end() {
        let settings = r#"{"context":{"fileName":["B.md","A.md"]}}"#;
        let (written, _) = install_context(Some(settings), FILE).expect("installs");

        assert_eq!(
            parsed(&written)["context"]["fileName"],
            json!(["B.md", "A.md", AGENTS_FILE])
        );
    }

    /// Already named, in either shape: nothing changes, byte for byte.
    #[test]
    fn agents_md_already_named_changes_nothing() {
        for settings in [
            r#"{"context":{"fileName":["AGENTS.md"]}}"#,
            r#"{ "context": { "fileName": ["GEMINI.md", "AGENTS.md"] } }"#,
        ] {
            let (written, outcome) = install_context(Some(settings), FILE).expect("installs");
            assert_eq!(outcome, Outcome::AlreadyInstalled, "{settings}");
            assert_eq!(written, settings);
        }
    }

    /// A `fileName` that is neither a name nor a list is refused by name, rather
    /// than overwritten with a guess.
    #[test]
    fn a_context_file_name_of_another_shape_is_refused() {
        let refused =
            install_context(Some(r#"{"context":{"fileName":42}}"#), FILE).expect_err("refused");
        assert!(refused.contains("context.fileName"), "{refused}");
        assert!(refused.contains(FILE), "{refused}");
        assert!(install_context(Some(r#"{"context":"x"}"#), FILE).is_err());
    }
}

#[cfg(test)]
mod compact_documents {
    use super::{Outcome, remove, remove_mcp, weave};
    use crate::command::Harness;

    /// A settings file on one line keeps its other properties when one is taken
    /// out, wherever the one taken out sits. Found removing Gemini CLI's hooks
    /// from a file a tool had written compactly; Claude Code's settings and
    /// `.mcp.json` go through the same edit.
    #[test]
    fn a_key_taken_out_of_a_one_line_document_leaves_the_rest() {
        for (text, left) in [
            (r#"{"hooks":{"X":[1]},"b":2}"#, r#"{"b":2}"#),
            (r#"{"a":1,"hooks":{"X":[1]},"b":2}"#, r#"{"a":1,"b":2}"#),
            (r#"{"a":1,"hooks":{"X":[1]}}"#, r#"{"a":1}"#),
        ] {
            assert_eq!(weave(text, "hooks", None).as_deref(), Some(left), "{text}");
        }
    }

    /// And one with a property per line is still cut by whole lines.
    #[test]
    fn a_key_with_a_line_to_itself_is_cut_with_its_line() {
        let text = "{\n  \"hooks\": {\"X\": [1]},\n  \"b\": 2\n}\n";

        assert_eq!(
            weave(text, "hooks", None).as_deref(),
            Some("{\n  \"b\": 2\n}\n")
        );
    }

    /// End to end through the uninstallers, on the file that exposed it.
    #[test]
    fn removing_from_a_one_line_settings_file_leaves_json() {
        let settings = r#"{"hooks":{"BeforeTool":[{"hooks":[{"type":"command","command":"archwarden hook gemini-cli"}]}]},"mcpServers":{"archwarden":{"command":"x","args":["mcp"]}},"theme":"Default"}"#;
        let protocol = Harness::GeminiCli.protocol();

        let (text, outcome) = remove(protocol, Some(settings)).expect("removes");
        assert_eq!(outcome, Outcome::Removed);
        let (text, outcome) = remove_mcp(Some(&text), protocol.settings).expect("still JSON");
        assert_eq!(outcome, Outcome::Removed);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).expect("valid JSON"),
            serde_json::json!({"theme": "Default"})
        );
    }
}

#[cfg(test)]
mod antigravity_tests {
    use super::{ANTIGRAVITY_HOOK, Outcome, install_antigravity, remove_antigravity};
    use serde_json::{Value, json};

    fn parsed(text: &str) -> Value {
        serde_json::from_str(text).expect("valid JSON")
    }

    /// One named hook, two events: the write one matched to the tools that write,
    /// the session one with its handler directly under the event. No `Stop`.
    #[test]
    fn antigravity_gets_a_named_hook_with_two_events() {
        let (written, outcome) =
            install_antigravity(None, "archwarden hook antigravity").expect("installs");
        let hook = &parsed(&written)[ANTIGRAVITY_HOOK];

        assert_eq!(outcome, Outcome::Installed);
        assert_eq!(hook["PreToolUse"][0]["matcher"], "write_file|edit_file");
        assert_eq!(
            hook["PreToolUse"][0]["hooks"][0],
            json!({"type": "command", "command": "archwarden hook antigravity"})
        );
        assert_eq!(
            hook["SessionStart"][0],
            json!({"type": "command", "command": "archwarden hook antigravity"})
        );
        assert!(hook.get("Stop").is_none(), "decision 44");
    }

    /// Ours by its name: a hook already under it is left as the user has it, and
    /// somebody else's hook beside it survives installing and removing.
    #[test]
    fn antigravitys_hook_is_recognised_by_name_and_others_survive() {
        let theirs = r#"{"lint":{"PostToolUse":[{"matcher":"run_command","hooks":[{"type":"command","command":"./lint.sh"}]}]}}"#;

        let (with_ours, outcome) =
            install_antigravity(Some(theirs), "archwarden hook antigravity").expect("installs");
        assert_eq!(outcome, Outcome::Installed);
        assert_eq!(parsed(&with_ours)["lint"], parsed(theirs)["lint"]);

        let edited = with_ours.replace("archwarden hook antigravity", "./wrapper.sh");
        let (again, outcome) =
            install_antigravity(Some(&edited), "archwarden hook antigravity").expect("installs");
        assert_eq!(outcome, Outcome::AlreadyInstalled);
        assert_eq!(again, edited, "the user's edit is kept");

        let (gone, outcome) = remove_antigravity(Some(&with_ours)).expect("removes");
        assert_eq!(outcome, Outcome::Removed);
        assert_eq!(parsed(&gone), parsed(theirs));

        let (unchanged, outcome) = remove_antigravity(Some(theirs)).expect("removes");
        assert_eq!(outcome, Outcome::NotInstalled);
        assert_eq!(unchanged, theirs);
    }
}
