//! Where each approved repository is, by volume and inode, with the identities
//! that it was first approved with. macOS can number an external drive
//! differently each time, and a person can move a project. Neither may cost a
//! project its environments, so an approval keeps its first identity here.
//!
//! Only the manager writes here. Nothing in a checkout can claim an identity.
use super::*;
use crate::journal::Journal;
use std::collections::BTreeSet;

/// One folder, wherever its volume is mounted from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spot {
    pub path: PathBuf,
    pub volume: String,
    pub inode: u64,
}
impl Spot {
    pub fn of(path: &Path) -> Result<Self> {
        Ok(Self {
            path: path.to_owned(),
            volume: cradle_engine::volume::id(path)?,
            inode: path.metadata()?.ino(),
        })
    }
    pub fn key(&self) -> String {
        hash(format!("{:?}|{}|{}", self.path, self.volume, self.inode))
    }
    fn here(&self) -> bool {
        self.path.canonicalize().is_ok_and(|p| p == self.path)
            && Self::of(&self.path).is_ok_and(|now| now == *self)
    }
    /// The same folder under another name, for example after a rename.
    fn same_folder(&self, other: &Self) -> bool {
        self.volume == other.volume && self.inode == other.inode
    }
}

// What a checkout or repository is called until it is approved. The device
// number only makes it distinct, and is never compared again after that.
pub(super) fn first_identity(
    root: &Path,
    common: &Path,
    admin: &Path,
    device: u64,
    inode: u64,
) -> String {
    hash(format!("{root:?}|{common:?}|{admin:?}|{device}|{inode}"))
}
pub(super) fn first_repository(common: &Path, device: u64, inode: u64) -> String {
    hash(format!("{common:?}|{device}|{inode}"))
}
/// An approved identity belongs to one place. A copy that stayed behind, or a
/// folder on another drive with the same numbers, gets its own.
pub(super) fn unclaimed(state: &Path, id: String, spot: &Spot) -> Result<String> {
    let claimed = all(state)?
        .iter()
        .any(|p| p.repository == id || p.of(&id).is_some());
    Ok(if claimed {
        hash(format!("{id}|{}|{}", spot.volume, spot.inode))
    } else {
        id
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tree {
    pub identity: String,
    pub root: PathBuf,
    /// Its Git administration folder. For the main checkout, `.git` itself.
    pub git: Spot,
    folder: Spot,
    /// Digest of the last line in its reflog. A copy has that line, and a
    /// fresh clone does not. The line itself names a person, so it isn't kept.
    history: Option<String>,
    /// Where it was before each confirmed move.
    former: Vec<PathBuf>,
}
impl Tree {
    /// Its administration folder, if the repository's own is now `common`.
    fn git_in(&self, common: &Path, before: Option<&Path>) -> Result<PathBuf> {
        if before == Some(&self.git.path) {
            return Ok(common.to_owned());
        }
        let name = self.git.path.file_name().context("Invalid Git path")?;
        Ok(common.join("worktrees").join(name))
    }
    fn proves(&self, now: &Spot) -> bool {
        self.git.same_folder(now)
            || self
                .history
                .as_ref()
                .is_some_and(|line| lines(&now.path).contains(line))
    }
    fn moved_to(&self, to: &Path, git: Spot) -> Result<Self> {
        let mut former = self.former.clone();
        former.retain(|path| path != to && *path != self.root);
        if self.root != to {
            former.push(self.root.clone());
        }
        Ok(Self {
            identity: self.identity.clone(),
            root: to.to_owned(),
            folder: Spot::of(to)?,
            history: last_line(&git.path),
            git,
            former,
        })
    }
    fn found_in(&self, main: &Path, common: &Path, before: Option<&Path>) -> Option<Self> {
        let git = self.git_in(common, before).ok()?;
        let to = if git == common {
            main.to_owned()
        } else {
            let link = fs::read_to_string(git.join("gitdir")).ok()?;
            Path::new(link.trim()).parent()?.canonicalize().ok()?
        };
        let now = Spot::of(&git).ok()?;
        self.proves(&now).then(|| self.moved_to(&to, now).ok())?
    }
    pub fn is_at(&self, root: &Path) -> bool {
        Spot::of(root).is_ok_and(|now| now == self.folder)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Place {
    version: family::Version,
    pub repository: String,
    common: Spot,
    /// Fixed when the project was first added. Database names and the keys of
    /// shared services derive from them.
    name: String,
    key: String,
    /// A confirmed move that still has to reach the approvals and the journal.
    moving: bool,
    trees: Vec<Tree>,
}
impl Place {
    pub fn tree(&self, git: &Spot) -> Option<&Tree> {
        self.trees.iter().find(|t| t.git == *git)
    }
    fn of(&self, identity: &str) -> Option<&Tree> {
        self.trees.iter().find(|t| t.identity == identity)
    }
    fn new(state: &Path, common: &Path) -> Result<Self> {
        let (name, key) = names(state, common)?;
        Ok(Self {
            version: family::Version,
            repository: repository_id(state, common)?,
            common: Spot::of(common)?,
            name,
            key,
            moving: false,
            trees: vec![],
        })
    }
    fn file(&self, state: &Path) -> PathBuf {
        state
            .join("places")
            .join(format!("{}.json", self.common.key()))
    }
    fn save(&self, state: &Path) -> Result<()> {
        private_dir(&state.join("places"))?;
        atomic(&self.file(state), &serde_json::to_vec_pretty(self)?)
    }
}

fn read(file: &Path) -> Result<Place> {
    let meta = file.symlink_metadata()?;
    ensure!(meta.is_file() && meta.uid() == unsafe { libc::geteuid() });
    serde_json::from_slice(&fs::read(file)?).context("Check the record of where a project is.")
}
fn all(state: &Path) -> Result<Vec<Place>> {
    let entries = match fs::read_dir(state.join("places")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e.into()),
    };
    let mut found = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "json") {
            found.push(read(&path)?);
        }
    }
    Ok(found)
}
pub(super) fn at(state: &Path, common: &Path) -> Result<Option<Place>> {
    let spot = Spot::of(common)?;
    let file = state.join("places").join(format!("{}.json", spot.key()));
    if !file.try_exists()? {
        return Ok(None);
    }
    let place = read(&file)?;
    ensure!(
        place.common == spot,
        "Check the record of where a project is."
    );
    Ok(Some(place))
}

pub(super) fn names(state: &Path, common: &Path) -> Result<(String, String)> {
    if let Some(place) = at(state, common)? {
        return Ok((place.name, place.key));
    }
    let name = compose_name(common.parent().context("Missing repository")?)?;
    let key = hash(common.as_os_str().as_encoded_bytes());
    // Another project took this key along when it moved. A repository that
    // now uses the old path must not reach its databases.
    let taken = all(state)?
        .iter()
        .any(|p| p.key == key && p.common.path != common);
    let key = if taken {
        hash(format!("{key}|{}", repository_id(state, common)?))
    } else {
        key
    };
    Ok((name, key))
}

fn lines(git: &Path) -> Vec<String> {
    let log = fs::read(git.join("logs/HEAD")).unwrap_or_default();
    log.split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
        .map(hash)
        .collect()
}
fn last_line(git: &Path) -> Option<String> {
    lines(git).pop()
}

/// Settings can exist before a project is approved. Keep their name valid.
pub fn reserve(state: &Path, root: &Path) -> Result<()> {
    let common = gitdir(root, "--git-common-dir")?;
    if at(state, &common)?.is_none() {
        Place::new(state, &common)?.save(state)?;
    }
    Ok(())
}

/// Save where an approved checkout is now.
pub fn record(state: &Path, p: &Project) -> Result<()> {
    let found = git_identity(state, &p.root)?;
    ensure!(
        found.identity == p.identity,
        "The Git worktree identity changed."
    );
    let saved = at(state, &found.common)?;
    let mut place = match saved.clone() {
        Some(place) => place,
        None => Place::new(state, &found.common)?,
    };
    let git = Spot::of(&found.git_dir)?;
    let former = place
        .of(&p.identity)
        .map(|t| t.former.clone())
        .unwrap_or_default();
    // Git removed the administration folder of a worktree that is gone.
    place
        .trees
        .retain(|t| t.identity != p.identity && t.git != git && t.git.path.is_dir());
    place.trees.push(Tree {
        identity: p.identity.clone(),
        root: p.root.clone(),
        folder: Spot::of(&p.root)?,
        history: last_line(&git.path),
        git,
        former,
    });
    place.trees.sort_by(|a, b| a.identity.cmp(&b.identity));
    if saved.as_ref() != Some(&place) {
        place.save(state)?;
    }
    family::rename_members(state, &place.repository, &place.trees)
}

/// Follow what Git did since the last look, and record approvals from earlier
/// versions while their drive still has the number they were saved with.
pub fn refresh(state: &Path) -> Result<()> {
    let mut places = all(state)?;
    for place in places.iter_mut().filter(|p| !p.moving) {
        let before = place.clone();
        for tree in place.trees.iter_mut().filter(|t| t.git.here()) {
            if let Some(line) = last_line(&tree.git.path) {
                tree.history = Some(line);
            }
        }
        if *place != before {
            place.save(state)?;
        }
    }
    for p in registered(state)? {
        let known = places
            .iter()
            .any(|place| place.of(&p.identity).is_some_and(|t| t.root == p.root));
        if !known
            && p.root.is_dir()
            && let Err(error) = record(state, &p)
        {
            eprintln!("Could not record where a project is: {error:#}");
        }
    }
    Ok(())
}

/// People can keep a link at a project's old path. Follow it only when the
/// target is where that project went, and leave every other alias refused.
pub fn follow(state: &Path, path: &Path) -> Option<PathBuf> {
    let real = path.canonicalize().ok()?;
    if real == path || !path.is_absolute() {
        return None;
    }
    let matches = |tree: &Tree| {
        tree.former.iter().any(|old| {
            let (from, to) = bases(old, &tree.root);
            path.strip_prefix(from)
                .is_ok_and(|rest| to.join(rest) == real)
        })
    };
    all(state)
        .ok()?
        .iter()
        .any(|p| p.trees.iter().any(matches))
        .then_some(real)
}
/// What remains of two paths without the ending they share.
fn bases<'a>(mut from: &'a Path, mut to: &'a Path) -> (&'a Path, &'a Path) {
    while from.file_name().is_some()
        && from.file_name() == to.file_name()
        && let (Some(a), Some(b)) = (from.parent(), to.parent())
    {
        (from, to) = (a, b);
    }
    (from, to)
}

#[derive(Debug, Serialize)]
pub struct Row {
    pub identity: String,
    pub branch: String,
    pub from: PathBuf,
    pub to: PathBuf,
}
#[derive(Debug)]
pub struct Plan {
    place: Place,
    pub rows: Vec<Row>,
}
impl Plan {
    pub fn view(&self) -> Result<Value> {
        let main = self.rows.iter().find(|r| {
            self.place
                .of(&r.identity)
                .is_some_and(|t| t.git == self.place.common)
        });
        let first = main.or(self.rows.first()).context("No worktrees")?;
        Ok(json!({
            "name":self.place.name,"from":first.from,"to":first.to,"worktrees":&self.rows,
            "token":hash(serde_json::to_vec(&(&self.place.repository, &self.place.common, &self.rows))?)
        }))
    }
    pub fn covers(&self, p: &Project) -> bool {
        let moves = |id: &str| self.rows.iter().any(|r| r.identity == id);
        moves(&p.identity) || p.compose.link.as_ref().is_some_and(|l| moves(&l.identity))
    }
}

fn quoted(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}
fn listed(paths: &[PathBuf]) -> String {
    let names: Vec<_> = paths.iter().map(|p| p.display().to_string()).collect();
    names.join(", ")
}

/// Before this version nothing recorded the volume. The saved identity covers
/// the path, the inode and the device number of that time, so find the number
/// that reproduces it. A different checkout has another inode.
fn earlier_device(group: &[&Project], common: &Path) -> Option<u64> {
    let found: Vec<_> = group
        .iter()
        .filter_map(|p| {
            ensure_real(&p.root).ok()?;
            let git = gitdir(&p.root, "--absolute-git-dir").ok()?;
            let inode = git.metadata().ok()?.ino();
            Some((p, git, inode))
        })
        .collect();
    // macOS numbers disks from major 1, minor 0.
    (0x0100_0000..0x0100_1000).find(|device| {
        found.iter().any(|(p, git, inode)| {
            first_identity(&p.root, common, git, *device, *inode) == p.identity
        })
    })
}
fn ensure_real(path: &Path) -> Result<()> {
    ensure!(path.canonicalize()? == path, "Use the real checkout path.");
    Ok(())
}

/// Check that `folder` holds the project that `selected` belongs to, with every
/// approved worktree. Changes nothing.
pub fn plan(state: &Path, saved: &[Project], selected: &Project, folder: &Path) -> Result<Plan> {
    ensure!(
        !selected.present(),
        "This worktree is still where Cradle expects it."
    );
    let root = checkout_root(&folder.canonicalize()?)
        .context("Choose the project’s main folder. It has to be a Git checkout.")?;
    let (main, _) = family::primary(&root)
        .context("Choose the project’s main folder, not one of its worktrees.")?;
    let common = gitdir(&main, "--git-common-dir")?;
    let spot = Spot::of(&common)?;
    let places = all(state)?;
    let old = places.iter().find(|p| p.of(&selected.identity).is_some());
    let mut group: Vec<_> = saved
        .iter()
        .filter(|p| {
            p.identity == selected.identity
                || p.compose.same_repository(&selected.compose)
                || old.is_some_and(|o| o.of(&p.identity).is_some())
        })
        .collect();
    group.sort_by_key(|p| p.env());
    if let Some(old) = old {
        ensure!(
            old.common == spot || !old.common.here(),
            "The project is still in {}. Rename or remove that folder first, so that only one copy uses these environments.",
            old.common
                .path
                .parent()
                .unwrap_or(&old.common.path)
                .display()
        );
    }
    let moves = |id: &str| group.iter().any(|p| p.identity == id);
    let taken = at(state, &common)?.is_some_and(|there| {
        saved
            .iter()
            .any(|p| !moves(&p.identity) && there.of(&p.identity).is_some())
    });
    ensure!(
        !taken && !saved.iter().any(|p| p.root == main && !moves(&p.identity)),
        "Cradle already has a separate project in {}. Remove that project from Cradle first.",
        main.display()
    );
    let unrecorded = |p: &&&Project| old.is_none_or(|o| o.of(&p.identity).is_none());
    let device = match group.iter().find(unrecorded) {
        Some(_) => earlier_device(&group, &common),
        None => None,
    };
    let mut place = match (old, device) {
        (Some(old), _) => Place {
            trees: vec![],
            ..old.clone()
        },
        (None, Some(device)) => Place {
            repository: first_repository(&common, device, spot.inode),
            ..Place::new(state, &common)?
        },
        (None, None) => anyhow::bail!(
            "Cradle has no record that can prove this is the same project. Put it back at {}, open Cradle there once, then move it again.",
            selected.root.display()
        ),
    };
    place.common = spot;
    place.moving = true;
    let previous = old.map(|o| o.common.path.clone());
    let old_main = previous.as_deref().and_then(Path::parent).unwrap_or(&main);

    // Removed worktrees can still have data here, which their identity finds.
    for tree in old.iter().flat_map(|o| &o.trees) {
        if !moves(&tree.identity)
            && let Some(tree) = tree.found_in(&main, &common, previous.as_deref())
        {
            place.trees.push(tree);
        }
    }

    let mut rows = Vec::new();
    let (mut absent, mut unrepaired) = (Vec::new(), BTreeSet::new());
    for p in &group {
        let known = old.and_then(|o| o.of(&p.identity));
        let git = match known {
            Some(tree) => tree.git_in(&common, previous.as_deref())?,
            None if ensure_real(&p.root).is_ok() => gitdir(&p.root, "--absolute-git-dir")?,
            None => {
                absent.push(p.root.clone());
                continue;
            }
        };
        let to = if git == common {
            main.clone()
        } else {
            // Git keeps the worktree's own path here, and a repair updates it.
            let link = fs::read_to_string(git.join("gitdir")).unwrap_or_default();
            let listed = Path::new(link.trim()).parent().unwrap_or(Path::new(""));
            let real = listed.canonicalize().unwrap_or_else(|_| {
                let (from, to) = bases(old_main, &main);
                p.root
                    .strip_prefix(from)
                    .map_or_else(|_| p.root.clone(), |rest| to.join(rest))
            });
            if !git.is_dir() || !real.is_dir() {
                absent.push(p.root.clone());
                continue;
            }
            if real != listed || gitdir(&real, "--absolute-git-dir").ok() != Some(git.clone()) {
                unrepaired.insert(real);
                continue;
            }
            real
        };
        let now = Spot::of(&git)?;
        let same = match known {
            Some(tree) => tree.proves(&now),
            None => device.is_some_and(|device| {
                let member = family::original(state, &place.repository, &p.identity);
                let root = member.as_deref().unwrap_or(&p.root);
                first_identity(root, &common, &git, device, now.inode) == p.identity
            }),
        };
        ensure!(
            same,
            "{} isn’t the checkout that Cradle knows from {}. Its Git history doesn’t match. Choose the folder that was moved, not a new clone or an older copy.",
            to.display(),
            p.root.display()
        );
        place.trees.push(match known {
            Some(tree) => tree.moved_to(&to, now)?,
            None => Tree {
                identity: p.identity.clone(),
                root: to.clone(),
                folder: Spot::of(&to)?,
                history: last_line(&git),
                git: now,
                former: vec![],
            },
        });
        rows.push(Row {
            identity: p.identity.clone(),
            branch: p.branch.clone(),
            from: p.root.clone(),
            to,
        });
    }
    ensure!(
        unrepaired.is_empty(),
        "Git still has an old worktree location. Run this in Terminal, then try again:\ngit -C {} worktree repair {}",
        quoted(&main),
        unrepaired
            .iter()
            .map(|p| quoted(p))
            .collect::<Vec<_>>()
            .join(" ")
    );
    ensure!(
        absent.is_empty(),
        "These worktrees didn’t come along: {}. Move them too, or clean them up under Leftovers first.",
        listed(&absent)
    );
    Ok(Plan { place, rows })
}

/// Saving the new place is the commit point. After an interruption the next
/// manager finishes with `settle`.
pub fn commit(state: &Path, plan: &Plan) -> Result<()> {
    plan.place.save(state)
}

/// Bring approvals, links, worktree records and the journal in line with every
/// confirmed move. Repeating it changes nothing.
pub fn settle(state: &Path, journal: &Journal) -> Result<()> {
    let places = all(state)?;
    for place in places.iter().filter(|p| p.moving) {
        for old in &places {
            if old.repository == place.repository && old.common != place.common {
                fs::remove_file(old.file(state))?;
            }
        }
        for p in registered(state)? {
            let mut saved = serde_json::to_value(&p)?;
            if place.relocate(&mut saved) {
                let next: Project = serde_json::from_value(saved)?;
                atomic(&next.config(state), &serde_json::to_vec_pretty(&next)?)?;
            }
        }
        let rows: Vec<_> = journal
            .read::<(Value, Value)>()?
            .into_iter()
            .filter(|(key, _)| !key.starts_with('#'))
            .filter_map(|(key, (mut p, s))| place.relocate(&mut p).then(|| (key, json!([p, s]))))
            .collect();
        journal.put_group(&rows)?;
        family::rename_members(state, &place.repository, &place.trees)?;
        Place {
            moving: false,
            ..place.clone()
        }
        .save(state)?;
    }
    Ok(())
}
impl Place {
    fn relocate(&self, saved: &mut Value) -> bool {
        let mut changed = false;
        let mut update = |item: &mut Value| {
            if let Some(tree) = item["identity"].as_str().and_then(|id| self.of(id)) {
                let root = json!(tree.root);
                changed |= item["root"] != root;
                item["root"] = root;
            }
        };
        update(saved);
        if saved["compose"]["link"].is_object() {
            update(&mut saved["compose"]["link"]);
        }
        changed
    }
}

#[cfg(test)]
#[path = "project_place_tests.rs"]
mod tests;
