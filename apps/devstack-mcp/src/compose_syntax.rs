//! Turn an ordinary Compose file into the small model that Cradle reviews and
//! runs. Nothing here reads the Mac's environment or opens a file. A field
//! that Cradle can't honor is refused by name, never dropped silently, unless
//! it only matters to a long-running Docker host.
use super::{Map, settings::EnvFile};
use anyhow::{Context, Result, bail, ensure};
use serde_yaml_ng::{Mapping, Value};

/// Stands for the worktree's own name until launch, so that every worktree of
/// a project has the same approval. YAML can't contain this character.
pub const NAME: &str = "\u{1}";

/// Mark the name of a value from .env that is only read at launch.
pub const OPEN: char = '\u{2}';
pub const CLOSE: char = '\u{3}';

/// Where `$NAME` finds a value.
pub struct Vars<'a> {
    pub values: &'a Map<String>,
    /// Keep the name, because the value could be private.
    pub hidden: bool,
    /// Use nothing for a name without a value, instead of refusing it.
    pub lenient: bool,
}

pub fn setting_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.len() <= 256
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// These change nothing about a local environment that Cradle starts, stops
/// and connects by itself.
const IGNORED: [&str; 14] = [
    "attach",
    "container_name",
    "hostname",
    "init",
    "labels",
    "logging",
    "mem_reservation",
    "networks",
    "pull_policy",
    "restart",
    "stdin_open",
    "stop_grace_period",
    "stop_signal",
    "tty",
];

pub struct Normal {
    pub services: Map<Value>,
    pub volumes: Vec<String>,
    /// Services that publish a port, in name order, with the container port.
    pub published: Vec<(String, u16)>,
    /// The service people open, when the file names it.
    pub open: Option<String>,
    pub sharing: Map<Sharing>,
}

fn blocked(field: &str) -> Option<&'static str> {
    Some(match field {
        "privileged"
        | "cap_add"
        | "devices"
        | "security_opt"
        | "sysctls"
        | "cgroup_parent"
        | "device_cgroup_rules"
        | "userns_mode" => "Cradle doesn't give containers extra access to the system.",
        "network_mode" | "pid" | "ipc" | "extra_hosts" | "dns" => {
            "Every environment has its own private network, and services reach each other by name."
        }
        "platform" => "Services run on Apple silicon. Use an image that supports arm64.",
        "extends" | "secrets" | "configs" | "links" | "volumes_from" | "tmpfs" | "ulimits"
        | "shm_size" | "read_only" | "develop" => "Cradle doesn't support it yet.",
        _ => return None,
    })
}

/// Compose's `${NAME}` forms. Only Cradle's own value and the file's defaults
/// are available.
pub fn interpolate(text: &str, vars: &Vars) -> Result<String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        if let Some(after) = rest.strip_prefix('$') {
            out.push('$');
            rest = after;
            continue;
        }
        let (name, operator, word);
        if let Some(inner) = rest.strip_prefix('{') {
            // A default can contain another variable.
            let mut depth = 1;
            let end = inner
                .char_indices()
                .find(|(_, c)| {
                    match c {
                        '{' => depth += 1,
                        '}' => depth -= 1,
                        _ => {}
                    }
                    depth == 0
                })
                .with_context(|| format!("Close the ${{ in {text:?}"))?
                .0;
            let body = &inner[..end];
            rest = &inner[end + 1..];
            let split = body
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(body.len());
            name = &body[..split];
            let tail = &body[split..];
            let size = if tail.starts_with(':') { 2 } else { 1 }.min(tail.len());
            ensure!(tail.is_char_boundary(size), "Review ${{{body}}}");
            (operator, word) = tail.split_at(size);
        } else {
            let split = rest
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(rest.len());
            name = &rest[..split];
            rest = &rest[split..];
            (operator, word) = ("", "");
        }
        ensure!(
            name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_'),
            "Write $$ for a plain dollar sign in {text:?}"
        );
        let value = if name == "CRADLE_NAME" {
            Some(NAME.to_owned())
        } else {
            // With a colon, an empty value counts as missing.
            vars.values
                .get(name)
                .filter(|value| !(operator.starts_with(':') && value.is_empty()))
                .map(|value| {
                    if vars.hidden {
                        format!("{OPEN}{name}{CLOSE}")
                    } else {
                        value.clone()
                    }
                })
        };
        match (operator, value) {
            (":+" | "+", Some(_)) => out.push_str(&interpolate(word, vars)?),
            (":+" | "+", None) => {}
            ("" | ":-" | "-" | ":?" | "?", Some(value)) => out.push_str(&value),
            (":-" | "-", None) => out.push_str(&interpolate(word, vars)?),
            ("", None) if vars.lenient => {}
            ("" | ":?" | "?", None) => bail!(
                "{name} has no value. Add it to .env in this checkout or the main one, or add a default such as ${{{name}:-value}}. Cradle doesn't read your shell's variables."
            ),
            _ => bail!("Review ${{{name}{operator}{word}}}"),
        }
    }
    out.push_str(rest);
    Ok(out)
}

fn interpolate_all(value: &mut Value, vars: &Vars) -> Result<()> {
    match value {
        Value::String(text) if text.contains('$') => {
            let new = interpolate(text, vars)?;
            // Compose reads a whole-value variable as its YAML type.
            *value = match serde_yaml_ng::from_str(&new) {
                Ok(typed @ (Value::Number(_) | Value::Bool(_))) => typed,
                _ => Value::String(new),
            };
        }
        Value::Sequence(items) => {
            for item in items {
                interpolate_all(item, vars)?;
            }
        }
        Value::Mapping(map) => {
            for (key, item) in map.iter_mut() {
                // Commands in x- fields run in a shell, which owns their $.
                let key = key.as_str().unwrap_or_default();
                if key.starts_with("x-") {
                    continue;
                }
                // These can hold passwords and tokens. Images, ports and
                // folders decide what someone approves, so those are resolved.
                let private = matches!(
                    key,
                    "environment"
                        | "command"
                        | "entrypoint"
                        | "healthcheck"
                        | "args"
                        | "user"
                        | "working_dir"
                );
                interpolate_all(
                    item,
                    &Vars {
                        hidden: vars.hidden || private,
                        ..*vars
                    },
                )?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Split a command as Compose does. There's no shell unless the file names one.
fn words(text: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') => {
                let next = chars.next().context("Finish the escape in the command")?;
                let word = word.get_or_insert_default();
                if !matches!(next, '"' | '\\' | '$' | '`' | '\n') {
                    word.push('\\');
                }
                if next != '\n' {
                    word.push(next);
                }
            }
            (Some(_), c) => word.get_or_insert_default().push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None, '\\') => {
                let next = chars.next().context("Finish the escape in the command")?;
                if next != '\n' {
                    word.get_or_insert_default().push(next);
                }
            }
            (None, c) if c.is_whitespace() => out.extend(word.take()),
            (None, c) => word.get_or_insert_default().push(c),
        }
    }
    ensure!(quote.is_none(), "Close the quote in the command");
    out.extend(word);
    Ok(out)
}

fn argv(value: &Value) -> Result<Vec<String>> {
    match value {
        Value::Null => Ok(Vec::new()),
        Value::String(text) => words(text),
        Value::Sequence(items) => items
            .iter()
            .map(|item| scalar(item).context("Use text for each part of the command"))
            .collect(),
        _ => bail!("Use text or a list for a command"),
    }
}

/// A name without a value takes it from .env.
fn pairs(value: &Value, what: &str, vars: &Vars) -> Result<Map<String>> {
    let mut out = Map::new();
    let mut add = |key: String, value: Option<String>| -> Result<()> {
        let value = match value {
            Some(value) => value,
            None => interpolate(&format!("${{{key}}}"), vars)?,
        };
        ensure!(
            !key.is_empty()
                && !key.starts_with(|c: char| c.is_ascii_digit())
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)),
            "Review the name {key:?} in {what}"
        );
        ensure!(
            !value.contains(['\r', '\n', '\0']),
            "{what} {key} must fit on one line"
        );
        out.insert(key, value);
        Ok(())
    };
    match value {
        Value::Null => {}
        Value::Mapping(map) => {
            for (key, value) in map {
                add(
                    scalar(key).with_context(|| format!("Review {what}"))?,
                    scalar(value),
                )?;
            }
        }
        Value::Sequence(items) => {
            for item in items {
                let item = scalar(item).with_context(|| format!("Review {what}"))?;
                match item.split_once('=') {
                    Some((key, value)) => add(key.into(), Some(value.into()))?,
                    None => add(item, None)?,
                }
            }
        }
        _ => bail!("Use a list or a mapping for {what}"),
    }
    Ok(out)
}

fn port(value: &Value) -> Result<u16> {
    let text = match value {
        Value::Mapping(map) => map.get("target").and_then(scalar),
        other => scalar(other),
    }
    .context("Review the ports")?;
    let (text, protocol) = text.split_once('/').unwrap_or((&text, "tcp"));
    ensure!(protocol == "tcp", "Only TCP ports can be used, not {text}");
    let target = text.rsplit(':').next().unwrap_or(text);
    target
        .parse()
        .ok()
        .filter(|p| *p > 0)
        .with_context(|| format!("Use one port at a time, not {text}"))
}

/// Compose durations such as 1m30s. Cradle checks only during startup, so a
/// long interval would just make people wait.
fn seconds(value: &Value) -> Result<u64> {
    let text = scalar(value).context("Review the health check times")?;
    let mut total = 0.0;
    let mut rest = text.as_str();
    while !rest.is_empty() {
        let digits = rest
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(rest.len());
        let amount: f64 = rest[..digits]
            .parse()
            .with_context(|| format!("Review the time {text}"))?;
        rest = &rest[digits..];
        let letters = rest
            .find(|c: char| c.is_ascii_digit())
            .unwrap_or(rest.len());
        total += amount
            * match &rest[..letters] {
                "h" => 3600.0,
                "m" => 60.0,
                "s" => 1.0,
                "ms" => 0.001,
                "us" => 0.000_001,
                _ => bail!("Review the time {text}"),
            };
        rest = &rest[letters..];
    }
    Ok((total.ceil() as u64).clamp(1, 15))
}

/// Compose sizes such as 512m or 1.5gb, in MiB.
fn memory(value: &Value) -> Result<u64> {
    let text = scalar(value)
        .context("Review the memory limit")?
        .to_ascii_lowercase();
    let split = text
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(text.len());
    let amount: f64 = text[..split]
        .parse()
        .with_context(|| format!("Review the memory limit {text}"))?;
    let mib = amount
        * match text[split..].trim_end_matches('b').trim_end_matches('i') {
            "" => 1.0 / 1_048_576.0,
            "k" => 1.0 / 1024.0,
            "m" => 1.0,
            "g" => 1024.0,
            _ => bail!("Review the memory limit {text}"),
        };
    ensure!(
        (16.0..=16384.0).contains(&mib),
        "Choose a memory limit from 16 MiB to 16 GiB, not {text}"
    );
    Ok(mib.ceil() as u64)
}

fn health(value: &Value) -> Result<Option<Value>> {
    let map = value.as_mapping().context("Review the health check")?;
    for key in map.keys() {
        let key = key.as_str().unwrap_or_default();
        ensure!(
            matches!(
                key,
                "test"
                    | "interval"
                    | "timeout"
                    | "retries"
                    | "start_period"
                    | "start_interval"
                    | "disable"
            ),
            "Unknown health check field {key}"
        );
    }
    if map.get("disable").and_then(Value::as_bool) == Some(true) {
        return Ok(None);
    }
    let shell = |text: &str| vec!["CMD".into(), "/bin/sh".into(), "-c".into(), text.to_owned()];
    let test = match map
        .get("test")
        .context("Add a test to the health check. Cradle can't use the image's own check yet.")?
    {
        Value::String(text) => shell(text),
        list => {
            let list = argv(list)?;
            match list.first().map(String::as_str) {
                Some("NONE") => return Ok(None),
                Some("CMD-SHELL") if list.len() == 2 => shell(&list[1]),
                Some("CMD") if list.len() > 1 && !list[1].is_empty() => list,
                _ => bail!("Start the health check with CMD or CMD-SHELL"),
            }
        }
    };
    let mut out = Mapping::new();
    out.insert("test".into(), serde_yaml_ng::to_value(test)?);
    for key in ["interval", "timeout"] {
        if let Some(time) = map.get(key) {
            out.insert(key.into(), format!("{}s", seconds(time)?).into());
        }
    }
    let retries = match map.get("retries") {
        Some(n) => Some(
            n.as_u64()
                .context("Use a number for health check retries")?,
        ),
        None => None,
    };
    // Compose doesn't count failures during the start period.
    if map.contains_key("start_period") {
        out.insert("retries".into(), 30.into());
    } else if let Some(n) = retries {
        out.insert("retries".into(), n.clamp(1, 30).into());
    }
    Ok(Some(Value::Mapping(out)))
}

enum Mount {
    Volume(String),
    Checkout(String, String),
}

fn mount(name: &str, index: usize, value: &Value, volumes: &mut Vec<String>) -> Result<Mount> {
    let (source, target, read_only) = match value {
        Value::Mapping(map) => {
            let text = |key: &str| map.get(key).and_then(scalar);
            let kind = text("type").unwrap_or_default();
            ensure!(
                matches!(kind.as_str(), "volume" | "bind"),
                "Use a volume for {name}. Cradle doesn't support {kind} mounts yet."
            );
            (
                text("source"),
                text("target").context("Add a target to the volume")?,
                map.get("read_only").and_then(Value::as_bool) == Some(true),
            )
        }
        other => {
            let text = scalar(other).context("Review the volumes")?;
            let parts: Vec<_> = text.split(':').collect();
            match parts[..] {
                [target] => (None, target.to_owned(), false),
                [source, target] => (Some(source.into()), target.to_owned(), false),
                [source, target, mode] => (
                    Some(source.into()),
                    target.to_owned(),
                    mode.split(',').any(|m| m == "ro"),
                ),
                _ => bail!("Review the volume {text}"),
            }
        }
    };
    let Some(source) = source else {
        let anonymous = format!("{name}-data-{index}");
        volumes.push(anonymous.clone());
        return Ok(Mount::Volume(format!("{anonymous}:{target}")));
    };
    ensure!(
        !source.starts_with(['/', '~']) && !source.split('/').any(|part| part == ".."),
        "{source} is outside this checkout. Cradle never gives containers other folders on your Mac."
    );
    if source.starts_with('.') || source.contains('/') {
        let target = target.trim_end_matches('/').to_owned();
        ensure!(
            target.starts_with('/')
                && target.len() <= 512
                && target[1..].split('/').all(|part| {
                    !matches!(part, "" | "." | "..") && !part.contains(['\0', '\\', '\n', '\u{1}'])
                }),
            "Mount {source} at an absolute path in the container"
        );
        return Ok(Mount::Checkout(source, target));
    }
    ensure!(!read_only, "Cradle can't mount {source} as read-only yet.");
    Ok(Mount::Volume(format!("{source}:{target}")))
}

fn depends(value: &Value) -> Result<Value> {
    let Value::Mapping(map) = value else {
        return Ok(value.clone());
    };
    let mut out = Mapping::new();
    for (dep, row) in map {
        let condition = row
            .get("condition")
            .and_then(Value::as_str)
            .unwrap_or("service_started");
        ensure!(
            condition != "service_completed_successfully",
            "Cradle can't wait for {} to finish yet.",
            dep.as_str().unwrap_or("a service")
        );
        let mut only = Mapping::new();
        only.insert("condition".into(), condition.into());
        out.insert(dep.clone(), Value::Mapping(only));
    }
    Ok(Value::Mapping(out))
}

fn build(value: &Value, vars: &Vars) -> Result<Value> {
    let Value::Mapping(map) = value else {
        return Ok(value.clone());
    };
    let mut out = Mapping::new();
    out.insert(
        "context".into(),
        map.get("context").cloned().unwrap_or_else(|| ".".into()),
    );
    for (key, value) in map {
        match key.as_str().unwrap_or_default() {
            "context" | "tags" | "labels" | "pull" => {}
            key @ ("dockerfile" | "target") => {
                let text = scalar(value).with_context(|| format!("Review build.{key}"))?;
                out.insert(key.into(), text.into());
            }
            "args" => {
                let args = pairs(value, "Build argument", vars)?;
                ensure!(
                    !args.values().any(|v| v.contains(NAME)),
                    "A build is the same for every worktree, so its arguments can't use CRADLE_NAME."
                );
                out.insert("args".into(), serde_yaml_ng::to_value(args)?);
            }
            other => bail!("Cradle doesn't support build.{other} yet."),
        }
    }
    Ok(Value::Mapping(out))
}

fn env_files(value: &Value) -> Result<Vec<EnvFile>> {
    let list = match value {
        Value::Sequence(items) => items.clone(),
        one => vec![one.clone()],
    };
    list.iter()
        .map(|item| {
            let (path, required) = match item {
                Value::Mapping(map) => (
                    map.get("path").and_then(Value::as_str),
                    map.get("required").and_then(Value::as_bool) != Some(false),
                ),
                text => (text.as_str(), true),
            };
            let path = path.context("Name the file under env_file")?;
            let path = path.strip_prefix("./").unwrap_or(path);
            ensure!(
                super::inputs::safe_relative(path),
                "{path} is outside this checkout. Use a file inside it for env_file."
            );
            Ok(EnvFile {
                path: path.to_owned(),
                required,
            })
        })
        .collect()
}
fn service(
    name: &str,
    value: Value,
    volumes: &mut Vec<String>,
    vars: &Vars,
) -> Result<(Value, Vec<u16>)> {
    let map = value.as_mapping().context("Describe the service")?;
    let mut out = Mapping::new();
    let mut published = Vec::new();
    for (key, value) in map {
        let key = key.as_str().context("Review the field names")?;
        if value.is_null() || key.starts_with("x-") || IGNORED.contains(&key) {
            continue;
        }
        let new = match key {
            "privileged" | "read_only" if value.as_bool() == Some(false) => continue,
            "image" | "working_dir" | "user" => scalar(value)
                .with_context(|| format!("Use text for {key}"))?
                .into(),
            "build" => build(value, vars)?,
            "command" | "entrypoint" => serde_yaml_ng::to_value(argv(value)?)?,
            "environment" => serde_yaml_ng::to_value(pairs(value, "Setting", vars)?)?,
            "env_file" => {
                out.insert(
                    "env_files".into(),
                    serde_yaml_ng::to_value(env_files(value)?)?,
                );
                continue;
            }
            "depends_on" => depends(value)?,
            "healthcheck" => match health(value)? {
                Some(health) => health,
                None => continue,
            },
            "profiles" => continue,
            // Only the memory limit applies to one copy on one Mac.
            "mem_limit" | "deploy" => {
                let limit = if key == "deploy" {
                    value
                        .get("resources")
                        .and_then(|v| v.get("limits"))
                        .and_then(|v| v.get("memory"))
                } else {
                    Some(value)
                };
                if let Some(limit) = limit {
                    out.insert("memory_mib".into(), memory(limit)?.into());
                }
                continue;
            }
            "expose" | "ports" => {
                for item in value.as_sequence().context("Use a list of ports")? {
                    let port = port(item)?;
                    if key == "ports" {
                        published.push(port);
                    }
                }
                continue;
            }
            "volumes" => {
                let items = value.as_sequence().context("Use a list of volumes")?;
                let (mut named, mut checkout) = (Vec::new(), Vec::new());
                for (i, item) in items.iter().enumerate() {
                    match mount(name, i, item, volumes)? {
                        Mount::Volume(text) => named.push(text),
                        Mount::Checkout(source, target) => checkout.push((source, target)),
                    }
                }
                out.insert("mounts".into(), serde_yaml_ng::to_value(checkout)?);
                serde_yaml_ng::to_value(named)?
            }
            other => match blocked(other) {
                Some(reason) => bail!("Remove {other}. {reason}"),
                None => bail!("Cradle doesn't know the field {other}."),
            },
        };
        out.insert(key.into(), new);
    }
    // A service with both runs the build. The name only tags the result.
    if out.contains_key("build") {
        out.remove("image");
    }
    Ok((Value::Mapping(out), published))
}

/// The project's own rules for one service, from its x-cradle field.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sharing {
    /// Runs inside the shared service, once for each worktree.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub setup: Vec<String>,
    /// Undoes a setup that didn't finish, so that it can run again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove: Vec<String>,
}

fn own_rules(value: &Value) -> Result<(bool, Option<Sharing>)> {
    let map = value.as_mapping().context("Use fields under x-cradle")?;
    let (mut open, mut shared, mut rules) = (false, false, Sharing::default());
    for (key, value) in map {
        // Text runs in a shell, which reads CRADLE_NAME from its environment.
        let command = || -> Result<Vec<String>> {
            let list = match value {
                Value::String(text) => vec!["/bin/sh".into(), "-c".into(), text.clone()],
                list => argv(list)?,
            };
            ensure!(
                !list.is_empty() && list.iter().all(|part| !part.contains(['\0', '\u{1}'])),
                "Review the commands under x-cradle"
            );
            Ok(list)
        };
        match key.as_str().unwrap_or_default() {
            "open" => open = value.as_bool().context("Use true or false for open")?,
            "share" => {
                shared = match value.as_str() {
                    Some("project") => true,
                    Some("worktree") => false,
                    _ => bail!("Use share: project, or share: worktree for a private copy."),
                }
            }
            "setup" => rules.setup = command()?,
            "remove" => rules.remove = command()?,
            other => bail!("Cradle doesn't know the field {other}."),
        }
    }
    ensure!(
        shared || rules == Sharing::default(),
        "Add share: project. A private copy doesn't need setup or remove."
    );
    ensure!(
        rules.remove.is_empty() || !rules.setup.is_empty(),
        "Add the setup command that remove undoes."
    );
    ensure!(
        !(open && shared),
        "The service that people open is always private to its worktree."
    );
    Ok((open, shared.then_some(rules)))
}

pub fn normalize(yaml: &str, env: &Map<String>) -> Result<Normal> {
    let vars = Vars {
        values: env,
        hidden: false,
        lenient: false,
    };
    let private = Vars {
        hidden: true,
        ..vars
    };
    ensure!(yaml.len() <= 262_144, "The Compose file is over 256 KiB");
    let mut doc: Value = serde_yaml_ng::from_str(yaml).context("Fix the YAML in compose.yaml")?;
    doc.apply_merge()
        .context("Review the << entries in compose.yaml")?;
    let root = doc.as_mapping().context("Add services to compose.yaml")?;
    for key in root.keys() {
        let key = key.as_str().unwrap_or_default();
        ensure!(
            matches!(
                key,
                "services" | "volumes" | "networks" | "name" | "version"
            ) || key.starts_with("x-"),
            "Cradle doesn't support {key} at the top of compose.yaml yet."
        );
    }
    let mut volumes = Vec::new();
    if let Some(declared) = root.get("volumes").and_then(Value::as_mapping) {
        for (name, options) in declared {
            let name = name.as_str().context("Review the volume names")?;
            let plain = options.as_mapping().is_none_or(|map| {
                map.iter().all(|(key, value)| match key.as_str() {
                    Some("driver") => value == "local",
                    Some("external") => value.as_bool() == Some(false),
                    Some("name" | "labels") => true,
                    _ => false,
                })
            });
            ensure!(
                plain,
                "Remove the options from the volume {name}. Cradle keeps each worktree's data in its own local volume."
            );
            volumes.push(name.to_owned());
        }
    }
    let listed = root
        .get("services")
        .and_then(Value::as_mapping)
        .context("Add services to compose.yaml")?;
    let mut services = Map::new();
    let mut published = Vec::new();
    let mut open = None;
    let mut sharing = Map::new();
    for (name, value) in listed {
        let name = name.as_str().context("Review the service names")?;
        // Compose starts these only when someone asks for the profile.
        if value
            .get("profiles")
            .and_then(Value::as_sequence)
            .is_some_and(|p| !p.is_empty())
        {
            continue;
        }
        let mut value = value.clone();
        let (value, ports) = interpolate_all(&mut value, &vars)
            .and_then(|()| service(name, value, &mut volumes, &private))
            .with_context(|| format!("Review {name} in compose.yaml"))?;
        if let Some(own) = listed.get(name).and_then(|v| v.get("x-cradle")) {
            let (opens, rules) =
                own_rules(own).with_context(|| format!("Review x-cradle on {name}"))?;
            ensure!(
                !opens || open.replace(name.to_owned()).is_none(),
                "Set open: true on one service only"
            );
            if let Some(rules) = rules {
                sharing.insert(name.to_owned(), rules);
            }
        }
        if let Some(first) = ports.first() {
            published.push((name.to_owned(), *first));
        }
        services.insert(name.to_owned(), value);
    }
    published.sort();
    Ok(Normal {
        services,
        volumes,
        published,
        open,
        sharing,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> Map<String> {
        [("TAG", "17"), ("TOKEN", "hunter2"), ("BLANK", "")]
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .into()
    }
    fn one(fields: &str) -> Result<Value> {
        let indented = fields.replace('\n', "\n    ");
        let yaml = format!("services:\n  web:\n    image: any\n    {indented}\n");
        Ok(normalize(&yaml, &env())?.services.remove("web").unwrap())
    }
    fn refusal(fields: &str) -> String {
        format!("{:#}", one(fields).unwrap_err())
    }

    #[test]
    fn variables_come_from_the_file_dot_env_and_the_worktree_name() {
        let values = env();
        let vars = Vars {
            values: &values,
            hidden: false,
            lenient: false,
        };
        for (input, expected) in [
            ("a$$b", "a$b"),
            ("${PORT:-80}", "80"),
            ("${A:-${B:-deep}}", "deep"),
            ("${A-x}/${B:+never}", "x/"),
            ("db/${CRADLE_NAME:-app}", "db/\u{1}"),
            ("${CRADLE_NAME:+on}", "on"),
            ("v$TAG", "v17"),
            ("${TAG:-9}", "17"),
            ("[${BLANK}|${BLANK-x}|${BLANK:-x}]", "[||x]"),
            ("${TAG:+a}${BLANK:+b}${BLANK+c}", "ac"),
        ] {
            assert_eq!(interpolate(input, &vars).unwrap(), expected, "{input}");
        }
        // HOME exists on every Mac, so this also proves it isn't read.
        for input in ["$HOME", "${HOME}", "${HOME:?}", "${HOME", "$1", "${A!b}"] {
            assert!(interpolate(input, &vars).is_err(), "{input}");
        }
        assert!(refusal("command: echo $HOME").contains("HOME has no value"));
    }

    #[test]
    fn possible_secrets_stay_names_and_visible_choices_are_resolved() {
        let read = one("environment: [TOKEN, 'URL=x:${TOKEN}@y', 'A=${NO:-b}']\ncommand: run ${TOKEN}\nhealthcheck: {test: 'ping $TOKEN'}\nenv_file: [./a.env, {path: b/c.env, required: false}]").unwrap();
        let image = normalize("services: {db: {image: 'db:$TAG'}}", &env()).unwrap();
        assert_eq!(image.services["db"]["image"], "db:17");
        let set = &read["environment"];
        assert_eq!(set["TOKEN"], "\u{2}TOKEN\u{3}");
        assert_eq!(set["URL"], "x:\u{2}TOKEN\u{3}@y");
        assert_eq!(set["A"], "b");
        assert_eq!(read["command"][1], "\u{2}TOKEN\u{3}");
        assert_eq!(read["env_files"][0]["path"], "a.env");
        assert_eq!(read["env_files"][1]["required"], false);
        let built = one("build: {context: ., args: {TOKEN: }}").unwrap();
        assert_eq!(built["build"]["args"]["TOKEN"], "\u{2}TOKEN\u{3}");
        assert!(
            !serde_yaml_ng::to_string(&(read, built))
                .unwrap()
                .contains("hunter2")
        );
        for path in ["../.env", "/etc/env", "~/x", "a/../../b"] {
            assert!(
                refusal(&format!("env_file: {path}")).contains("outside"),
                "{path}"
            );
        }
    }

    #[test]
    fn memory_limits_come_from_either_field() {
        for (fields, mib) in [
            ("mem_limit: 512m", 512),
            ("mem_limit: 1073741824", 1024),
            (
                "deploy: {replicas: 2, resources: {limits: {memory: 1.5GB}}}",
                1536,
            ),
        ] {
            assert_eq!(one(fields).unwrap()["memory_mib"], mib, "{fields}");
        }
        assert!(
            one("deploy: {replicas: 2}")
                .unwrap()
                .get("memory_mib")
                .is_none()
        );
        assert!(one("mem_limit: lots").is_err() && one("mem_limit: 1m").is_err());
    }

    #[test]
    fn commands_split_like_compose() {
        for (input, expected) in [
            ("nginx -g 'daemon off;'", vec!["nginx", "-g", "daemon off;"]),
            (
                r#"sh -c "echo \"hi\" && ls""#,
                vec!["sh", "-c", r#"echo "hi" && ls"#],
            ),
            (r"a\ b ''", vec!["a b", ""]),
            ("  ", vec![]),
        ] {
            assert_eq!(words(input).unwrap(), expected, "{input}");
        }
        assert!(words("echo 'open").is_err());
    }

    #[test]
    fn common_fields_keep_their_meaning() {
        let web = one("restart: always\ntty: true\nnetworks: [front]\nuser: 1000\nenvironment: [A=b=c, D=]\nentrypoint: /run.sh\nhealthcheck:\n  test: curl -f localhost\n  interval: 1m30s\n  start_period: 40s").unwrap();
        assert!(web.get("restart").is_none() && web.get("networks").is_none());
        assert_eq!(web["user"], "1000");
        assert_eq!(web["environment"]["A"], "b=c");
        assert_eq!(web["environment"]["D"], "");
        assert_eq!(web["entrypoint"][0], "/run.sh");
        assert_eq!(web["healthcheck"]["test"][3], "curl -f localhost");
        assert_eq!(web["healthcheck"]["interval"], "15s");
        assert_eq!(web["healthcheck"]["retries"], 30);
    }

    #[test]
    fn shared_blocks_ports_and_profiles_follow_compose() {
        let read = normalize(
            "x-common: &common\n  environment: {A: b}\nservices:\n  web:\n    <<: *common\n    image: any\n    ports: ['127.0.0.1:8080:80/tcp', 9000]\n  api:\n    image: any\n    ports: [{target: 4000, published: 4000}]\n    volumes: ['/cache', 'data:/data']\n  tool:\n    image: any\n    profiles: [debug]\nvolumes:\n  data:\n",
            &env(),
        )
        .unwrap();
        assert_eq!(read.services["web"]["environment"]["A"], "b");
        assert!(!read.services.contains_key("tool"));
        assert_eq!(read.published, [("api".into(), 4000), ("web".into(), 80)]);
        assert_eq!(read.services["api"]["volumes"][0], "api-data-0:/cache");
        assert_eq!(read.volumes, ["data", "api-data-0"]);
    }

    #[test]
    fn refusals_name_the_field_and_the_reason() {
        for (fields, reason) in [
            ("privileged: true", "Remove privileged"),
            ("network_mode: host", "own private network"),
            (
                "volumes: ['/var/run/docker.sock:/s']",
                "outside this checkout",
            ),
            ("volumes: ['~/.ssh:/s']", "outside this checkout"),
            ("volumes: ['./a/../../b:/s']", "outside this checkout"),
            ("environment: [MISSING]", "MISSING has no value"),
            ("environment: {A: \"x\\ny\"}", "one line"),
            ("ports: ['53:53/udp']", "Only TCP"),
            ("ports: ['3000-3005:3000-3005']", "one port at a time"),
            ("inputs: injected", "doesn't know the field inputs"),
        ] {
            let error = refusal(fields);
            assert!(
                error.contains(reason) && error.contains("Review web"),
                "{fields}: {error}"
            );
        }
        assert!(one("privileged: false").is_ok());
        assert!(normalize("services: {}\nsecrets: {}", &env()).is_err());
        assert!(
            normalize("services: {}\nvolumes: {d: {external: true}}", &env()).is_err(),
            "an external volume belongs to something else"
        );
    }

    #[test]
    fn sharing_is_described_by_the_project() {
        let read = |own: &str| {
            let yaml = format!("services:\n  db:\n    image: any\n    x-cradle: {own}\n");
            normalize(&yaml, &env())
        };
        let rules = read("{share: project, setup: 'make \"$CRADLE_NAME\"', remove: [undo, now]}")
            .unwrap()
            .sharing;
        assert_eq!(
            rules["db"].setup,
            ["/bin/sh", "-c", "make \"$CRADLE_NAME\""]
        );
        assert_eq!(rules["db"].remove, ["undo", "now"]);
        assert!(read("{share: worktree}").unwrap().sharing.is_empty());
        for bad in [
            "{share: machine}",
            "{setup: make}",
            "{share: project, remove: undo}",
            "{share: project, open: true}",
            "{share: project, setup: ''}, extra: 1",
            "{shared: project}",
        ] {
            assert!(read(bad).is_err(), "{bad}");
        }
    }
}
