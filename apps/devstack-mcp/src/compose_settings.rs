//! Values from the project's `.env` and `env_file` files. An approval holds
//! only their names. Values are read at launch, stay out of logs and errors,
//! and go to the services that the Compose file gives them to.
use super::{Map, syntax};
use crate::project::{Project, git};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

pub const FILE: &str = ".env";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EnvFile {
    pub path: String,
    pub required: bool,
}

/// A new worktree rarely has the files that Git ignores, so the main checkout
/// of the same repository supplies the ones that are missing.
pub struct Settings {
    folders: Vec<PathBuf>,
    pub values: Map<String>,
    own: String,
    // Filled only after a provider verifies the login. Never interpolated
    // into other variables, builds or commands.
    pub(super) connections: Map<(String, String)>,
}

fn read(folder: &Path, folders: &[PathBuf], file: &str) -> Result<Option<Vec<u8>>> {
    let path = folder.join(file);
    let Ok(real) = path.canonicalize() else {
        return Ok(None);
    };
    // People link a worktree's file to the main checkout's. Any other target
    // could be a private file that has nothing to do with the project.
    ensure!(
        folders.iter().any(|f| real.starts_with(f)),
        "{file} links to a file outside this repository's checkouts"
    );
    let source = fs::File::open(&real).with_context(|| format!("Could not read {file}"))?;
    ensure!(source.metadata()?.is_file(), "{file} isn't a file");
    let mut data = Vec::new();
    source.take(262_145).read_to_end(&mut data)?;
    ensure!(data.len() <= 262_144, "{file} is over 256 KiB");
    Ok(Some(data))
}

impl Settings {
    pub fn load(root: &Path) -> Result<Self> {
        let mut folders = vec![root.to_path_buf()];
        let common = git(
            root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        let common = Path::new(std::str::from_utf8(&common)?.trim_end());
        // A bare repository has no checkout of its own.
        if common.file_name().is_some_and(|name| name == ".git")
            && let Some(main) = common.parent().and_then(|p| p.canonicalize().ok())
            && main != root
        {
            folders.push(main);
        }
        let mut found = Self {
            folders,
            values: Map::new(),
            own: String::new(),
            connections: Map::new(),
        };
        if let Some(values) = found.file(FILE)? {
            found.values = values;
        }
        Ok(found)
    }
    pub fn of(p: &Project) -> Result<Self> {
        let mut found = Self::load(&p.root)?;
        found.own = p.scoped_name();
        Ok(found)
    }
    pub fn connect(&mut self, alias: &str, key: &str, uri: String) {
        self.connections.insert(alias.into(), (key.into(), uri));
    }
    pub fn raw(&self, file: &str) -> Result<Option<Vec<u8>>> {
        for folder in &self.folders {
            if let Some(data) = read(folder, &self.folders, file)? {
                return Ok(Some(data));
            }
        }
        Ok(None)
    }
    pub fn file(&self, file: &str) -> Result<Option<Map<String>>> {
        let Some(data) = self.raw(file)? else {
            return Ok(None);
        };
        let text = String::from_utf8(data)
            .ok()
            .with_context(|| format!("{file} isn't plain text"))?;
        Ok(Some(parse(&text, file, &self.values)?))
    }
    /// Replace the placeholders that an approval holds.
    pub fn fill(&self, text: &str) -> Result<String> {
        let mut out = text.replace(syntax::NAME, &self.own);
        while let Some(at) = out.find(syntax::OPEN) {
            let size = out[at..]
                .find(syntax::CLOSE)
                .context("Review the Compose variables")?;
            let name = out[at + 1..at + size].to_owned();
            let value = self
                .values
                .get(&name)
                .with_context(|| format!("App settings: add {name} to {FILE}"))?;
            out.replace_range(at..=at + size, value);
        }
        Ok(out)
    }
}

/// The same rules as Compose: quotes, comments, `export` and `$` variables.
/// Errors name a setting or a line, never a value.
fn parse(text: &str, file: &str, outer: &Map<String>) -> Result<Map<String>> {
    let mut found: Map<String> = Map::new();
    let mut rest = text.trim_start_matches('\u{feff}');
    let mut number = 0;
    while !rest.is_empty() {
        let (line, after) = rest.split_once('\n').unwrap_or((rest, ""));
        rest = after;
        number += 1;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        // A name alone takes its value from the shell, which Cradle never reads.
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim_end();
        ensure!(
            syntax::setting_name(key),
            "Review the name on line {number} of {file}"
        );
        let value = value.trim_start();
        let expanded = if let Some(quote) = value.chars().next().filter(|c| "'\"`".contains(*c)) {
            let (inner, tail) = quoted(&value[1..], quote).with_context(|| {
                format!("{key} in {file} needs a closing quote on the same line")
            })?;
            ensure!(
                tail.trim().is_empty() || tail.trim_start().starts_with('#'),
                "Review the text after {key} in {file}"
            );
            if quote == '"' {
                expand(&escapes(inner), key, file, &found, outer)?
            } else {
                inner.to_owned()
            }
        } else {
            let end = value
                .char_indices()
                .find(|(i, c)| *c == '#' && (*i == 0 || value[..*i].ends_with([' ', '\t'])))
                .map_or(value.len(), |(i, _)| i);
            expand(value[..end].trim_end(), key, file, &found, outer)?
        };
        ensure!(
            expanded.len() <= 65_536 && !expanded.contains(['\r', '\n', '\0']),
            "{key} in {file} must fit on one line"
        );
        found.insert(key.to_owned(), expanded);
    }
    Ok(found)
}
fn quoted(text: &str, quote: char) -> Option<(&str, &str)> {
    let mut escaped = false;
    for (i, c) in text.char_indices() {
        if c == quote && !escaped {
            return Some((&text[..i], &text[i + 1..]));
        }
        escaped = quote == '"' && c == '\\' && !escaped;
    }
    None
}
/// `\$` stays a plain dollar sign, which the next step writes as `$$`.
fn escapes(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('$') => out.push_str("$$"),
            Some(c @ ('"' | '\\')) => out.push(c),
            Some(other) => out.extend(['\\', other]),
            None => out.push('\\'),
        }
    }
    out
}
fn expand(
    text: &str,
    key: &str,
    file: &str,
    found: &Map<String>,
    outer: &Map<String>,
) -> Result<String> {
    let mut known = outer.clone();
    known.extend(found.clone());
    // A password can contain a lone dollar sign. Compose keeps it when no
    // name follows, and uses nothing for a name without a value.
    let mut plain = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        plain.push(c);
        if c != '$' {
            continue;
        }
        match chars.peek() {
            Some('$') => plain.extend(chars.next()),
            Some(c) if c.is_ascii_alphabetic() || matches!(c, '_' | '{') => {}
            _ => plain.push('$'),
        }
    }
    let vars = syntax::Vars {
        values: &known,
        hidden: false,
        lenient: true,
    };
    let Ok(value) = syntax::interpolate(&plain, &vars) else {
        bail!("Review the $ in {key} in {file}. Put the value in single quotes to keep it as is.");
    };
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_follow_the_rules_that_compose_uses() -> Result<()> {
        let text = "\u{feff}# comment\n\nexport A=one\nB = two words # note\nC='$A #x' # note\n\
            D=\"$A\\t\\\"q\\\" \\$A\"\nE=${A}/x#y\nF=\nG=pa$$ed$\nSHELL_ONLY\nH=${NOPE:-dflt}\r\nI=$OUT-$NOPE\nJ=a=b\n";
        let outer = Map::from([("OUT".to_owned(), "outer".to_owned())]);
        let read = parse(text, ".env", &outer)?;
        for (key, value) in [
            ("A", "one"),
            ("B", "two words"),
            ("C", "$A #x"),
            ("D", "one\t\"q\" $A"),
            ("E", "one/x#y"),
            ("F", ""),
            ("G", "pa$ed$"),
            ("H", "dflt"),
            ("I", "outer-"),
            ("J", "a=b"),
        ] {
            assert_eq!(read[key], value, "{key}");
        }
        assert_eq!(read.len(), 10);
        for (bad, says) in [
            ("KEY='open-hunter2", "KEY in .env needs a closing quote"),
            ("KEY=\"a\\nhunter2\"", "must fit on one line"),
            ("KEY='x' hunter2", "after KEY"),
            ("BAD NAME=hunter2", "line 1"),
            ("KEY=${hunter2", "single quotes"),
        ] {
            let error = format!("{:#}", parse(bad, ".env", &outer).unwrap_err());
            assert!(error.contains(says), "{bad}: {error}");
            assert!(!error.contains("hunter2"), "{error}");
        }
        Ok(())
    }

    #[test]
    fn a_worktree_uses_its_own_file_first_and_never_one_from_elsewhere() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let main = base.join("main");
        fs::create_dir(&main)?;
        git(&main, &["init", "-qb", "main"])?;
        fs::write(main.join("compose.yaml"), "services: {}")?;
        git(&main, &["add", "."])?;
        let author = ["-c", "user.name=Cradle", "-c", "user.email=test@localhost"];
        git(&main, &[&author[..], &["commit", "-qm", "test"]].concat())?;
        let child = base.join("child");
        git(
            &main,
            &["worktree", "add", "-qb", "child", child.to_str().unwrap()],
        )?;
        fs::write(main.join(".env"), "A=main\nB=main")?;
        fs::write(main.join("app.env"), "C=$A")?;
        let found = Settings::load(&child)?;
        assert_eq!(found.values["B"], "main");
        assert_eq!(found.file("app.env")?.unwrap()["C"], "main");
        assert_eq!(found.file("absent.env")?, None);
        // One file wins as a whole, as it would with Compose.
        fs::write(child.join(".env"), "A=child")?;
        let found = Settings::load(&child)?;
        assert_eq!(found.values, Map::from([("A".into(), "child".into())]));
        assert_eq!(found.file("app.env")?.unwrap()["C"], "child");
        fs::remove_file(child.join(".env"))?;
        std::os::unix::fs::symlink(main.join(".env"), child.join(".env"))?;
        assert_eq!(Settings::load(&child)?.values["A"], "main");
        // The main checkout never borrows from a worktree.
        assert_eq!(Settings::load(&main)?.folders, [main]);
        fs::remove_file(child.join(".env"))?;
        fs::write(base.join("private"), "SECRET=hunter2")?;
        std::os::unix::fs::symlink(base.join("private"), child.join(".env"))?;
        let error = Settings::load(&child).err().unwrap().to_string();
        assert!(error.contains("outside this repository"), "{error}");
        Ok(())
    }
}
