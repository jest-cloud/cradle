use super::*;
use std::os::unix::fs::symlink;

/// An APFS volume in a disk image, at a folder of our choice.
struct Drive {
    image: PathBuf,
    folder: PathBuf,
}
fn hdiutil(args: &[&std::ffi::OsStr]) -> Result<()> {
    // Spotlight or another image can keep a disk busy for a moment.
    let mut error = String::new();
    for _ in 0..5 {
        let done = Command::new("/usr/bin/hdiutil").args(args).output()?;
        if done.status.success() {
            return Ok(());
        }
        error = String::from_utf8_lossy(&done.stderr).into_owned();
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    anyhow::bail!("hdiutil: {error}")
}
impl Drive {
    fn new(base: &Path, name: &str) -> Result<Self> {
        let drive = Self {
            image: base.join(format!("{name}.sparseimage")),
            folder: base.join(name),
        };
        fs::create_dir(&drive.folder)?;
        let mut args = [
            "create", "-quiet", "-size", "40m", "-type", "SPARSE", "-fs", "APFS",
        ]
        .map(AsRef::as_ref)
        .to_vec();
        args.extend(["-volname".as_ref(), name.as_ref(), drive.image.as_os_str()]);
        hdiutil(&args)?;
        drive.attach()?;
        Ok(drive)
    }
    fn attach(&self) -> Result<()> {
        let mut args = [
            "attach",
            "-quiet",
            "-nobrowse",
            "-owners",
            "on",
            "-mountpoint",
        ]
        .map(AsRef::as_ref)
        .to_vec();
        args.extend([self.folder.as_os_str(), self.image.as_os_str()]);
        hdiutil(&args)
    }
    fn detach(&self) -> Result<()> {
        hdiutil(&[
            "detach".as_ref(),
            "-quiet".as_ref(),
            "-force".as_ref(),
            self.folder.as_os_str(),
        ])
    }
    /// Connect it again once other drives have taken its device number.
    fn reconnect(&self, base: &Path) -> Result<Vec<Drive>> {
        let before = self.folder.metadata()?.dev();
        let mut others = Vec::new();
        while others.len() < 6 {
            self.detach()?;
            others.push(Drive::new(base, &format!("other-{}", others.len()))?);
            self.attach()?;
            if self.folder.metadata()?.dev() != before {
                return Ok(others);
            }
        }
        anyhow::bail!("The drive kept its device number")
    }
}
impl Drop for Drive {
    fn drop(&mut self) {
        let _ = self.detach();
    }
}

struct Lab {
    _temp: tempfile::TempDir,
    base: PathBuf,
    state: PathBuf,
}
impl Lab {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let state = base.join("state");
        private_dir(&state)?;
        crate::TEST_STATE.set(Some(state.clone()));
        Ok(Self {
            _temp: temp,
            base,
            state,
        })
    }
    fn approve(&self, p: &Project) -> Result<()> {
        atomic(&p.config(&self.state), &serde_json::to_vec(p)?)?;
        record(&self.state, p)
    }
    fn moved(&self, p: &Project, folder: &Path) -> Result<Plan> {
        plan(&self.state, &registered(&self.state)?, p, folder)
    }
}

fn commit_all(root: &Path, text: &str) -> Result<()> {
    git(root, &["add", "."])?;
    let who = ["-c", "user.name=T", "-c", "user.email=t@example.invalid"];
    git(root, &[&who[..], &["commit", "-qm", text]].concat())?;
    Ok(())
}
fn worktree(main: &Path, branch: &str, path: &Path) -> Result<()> {
    let path = path.to_str().unwrap();
    git(main, &["worktree", "add", "-q", "-b", branch, path])?;
    Ok(())
}
const COMPOSE: &str = "services:
  web: {image: nginx, ports: ['80'], depends_on: [db]}
  db: {image: postgres, x-cradle: {share: project}}
";
fn shop(parent: &Path) -> Result<PathBuf> {
    let root = parent.join("shop");
    fs::create_dir_all(&root)?;
    git(&root, &["init", "-q", "-b", "main"])?;
    fs::write(root.join("compose.yaml"), COMPOSE)?;
    commit_all(&root, "Base")?;
    Ok(root)
}
fn copy(from: &Path, to: &Path) -> Result<()> {
    let done = Command::new("/bin/cp")
        .arg("-Rp")
        .args([from, to])
        .status()?;
    ensure!(done.success());
    Ok(())
}
fn refused(result: Result<Plan>, text: &str) {
    let error = format!("{:#}", result.expect_err(text));
    assert!(error.contains(text), "{error}");
}
/// What an earlier version saved for this checkout and its repository.
fn earlier_ids(root: &Path) -> Result<(String, String)> {
    let common = gitdir(root, "--git-common-dir")?;
    let admin = gitdir(root, "--absolute-git-dir")?;
    let (c, a) = (common.metadata()?, admin.metadata()?);
    Ok((
        first_identity(root, &common, &admin, a.dev(), a.ino()),
        first_repository(&common, c.dev(), c.ino()),
    ))
}

#[test]
fn a_reconnected_drive_keeps_its_projects_and_refuses_an_impostor() -> Result<()> {
    let lab = Lab::new()?;
    let drive = Drive::new(&lab.base, "drive")?;
    let main = shop(&drive.folder)?;
    let linked = drive.folder.join("linked");
    worktree(&main, "feat", &linked)?;
    let before = [Project::discover(&main)?, Project::discover(&linked)?];
    for p in &before {
        lab.approve(p)?;
    }
    let repo = repository(&main)?;
    let _other = drive.reconnect(&lab.base)?;
    assert_eq!(Project::discover(&main)?, before[0]);
    assert_eq!(Project::discover(&linked)?, before[1]);
    assert_eq!(repository(&linked)?, repo);
    assert!(before.iter().all(Project::present));

    fs::rename(&main, drive.folder.join("aside"))?;
    shop(&drive.folder)?;
    assert!(!before[0].present() && !before[1].present());
    assert_ne!(repository(&main)?, repo);
    // Even with the same path, device number and inode, it is another drive.
    let spot = Spot::of(&main.join(".git"))?;
    let taken = before[0].identity.clone();
    assert_ne!(unclaimed(&lab.state, taken.clone(), &spot)?, taken);
    Ok(())
}

#[test]
fn a_removed_worktree_finds_its_data_when_it_is_added_again() -> Result<()> {
    let lab = Lab::new()?;
    let drive = Drive::new(&lab.base, "drive")?;
    let main = shop(&lab.base)?;
    let linked = lab.base.join("linked");
    worktree(&main, "feat", &linked)?;
    let [first, second] = [Project::discover(&main)?, Project::discover(&linked)?];
    // Data from an earlier version is found by the identity it always had.
    assert_eq!(second.identity, earlier_ids(&linked)?.0);
    lab.approve(&first)?;
    lab.approve(&second)?;
    fs::remove_file(second.config(&lab.state))?;
    let journal = Journal::open(&lab.state)?;
    journal.put("closed/job", &(&second, json!({"retention":{}})))?;
    let to = drive.folder.join("shop");
    copy(&main, &to)?;
    fs::rename(&main, lab.base.join("old"))?;
    git(&to, &["worktree", "repair", linked.to_str().unwrap()])?;
    commit(&lab.state, &lab.moved(&first, &to)?)?;
    settle(&lab.state, &journal)?;
    assert_eq!(Project::discover(&linked)?, second);
    Ok(())
}

#[test]
fn identities_from_earlier_versions_survive_the_update_and_a_reconnect() -> Result<()> {
    let lab = Lab::new()?;
    let drive = Drive::new(&lab.base, "drive")?;
    let main = shop(&drive.folder)?;
    let linked = drive.folder.join("linked");
    worktree(&main, "feat", &linked)?;

    let workspace = crate::profile::workspace(&lab.state);
    let settings = workspace.join("projects");
    let repo = earlier_ids(&main)?.1;
    for dir in [workspace, settings.clone(), settings.join(&repo)] {
        private_dir(&dir)?;
    }
    let mut old = Vec::new();
    for root in [&main, &linked] {
        let mut p = Project::discover(root)?;
        p.identity = earlier_ids(root)?.0;
        atomic(&p.config(&lab.state), &serde_json::to_vec(&p)?)?;
        old.push(p);
    }
    // A worktree that Git moved has a record named after the device number.
    let admin = gitdir(&linked, "--absolute-git-dir")?;
    let members = settings.join(&repo).join("environments");
    private_dir(&members)?;
    let key = first_repository(&admin, admin.metadata()?.dev(), admin.metadata()?.ino());
    let member = json!({"version":1,"original":linked,"identity":old[1].identity,"admin":admin});
    fs::write(members.join(format!("{key}.yaml")), member.to_string())?;

    // Before anything is recorded, the saved identities already apply.
    assert_eq!(repository(&main)?, repo);
    for p in &old {
        assert_eq!(Project::discover(&p.root)?, *p);
    }
    let database = old[1].scoped_name();
    refresh(&lab.state)?;
    let other = drive.reconnect(&lab.base)?;
    assert_eq!(repository(&main)?, repo);
    for p in &old {
        assert_eq!(Project::discover(&p.root)?, *p);
    }
    let moved = drive.folder.join("elsewhere");
    let paths = [linked.to_str().unwrap(), moved.to_str().unwrap()];
    git(&main, &["worktree", "move", paths[0], paths[1]])?;
    let after = Project::discover(&moved)?;
    assert_eq!((&after.host, after.scoped_name()), (&old[1].host, database));
    git(&main, &["worktree", "move", paths[1], paths[0]])?;

    // Without a record the number is lost. The saved identity still proves
    // that this is the same folder, but a person has to confirm it.
    fs::remove_dir_all(lab.state.join("places"))?;
    fs::rename(&members, settings.join("unused"))?;
    assert_ne!(Project::discover(&main)?.identity, old[0].identity);

    let found = lab.moved(&old[0], &main)?;
    assert_eq!(found.place.repository, repo);
    commit(&lab.state, &found)?;
    settle(&lab.state, &Journal::open(&lab.state)?)?;
    assert!(old.iter().all(Project::present));
    drop(other);
    Ok(())
}

#[test]
fn a_confirmed_move_to_another_drive_keeps_everything() -> Result<()> {
    let lab = Lab::new()?;
    let drive = Drive::new(&lab.base, "drive")?;
    let home = lab.base.join("home");
    let main = shop(&home)?;
    let linked = home.join("nested/linked");
    fs::create_dir(home.join("nested"))?;
    worktree(&main, "feat", &linked)?;
    let approved = [Project::discover(&main)?, Project::discover(&linked)?];
    for p in &approved {
        lab.approve(p)?;
    }
    let defaults = family::Defaults::new(&approved[0])?;
    defaults.save(&lab.state)?;
    defaults.remember(&lab.state, &approved[1])?;
    let journal = Journal::open(&lab.state)?;
    for p in &approved {
        journal.put(&p.env(), &(p, json!({"private":["db"]})))?;
    }
    journal.put("#other", &json!([1]))?;
    let repo = repository(&main)?;
    refused(
        lab.moved(&approved[0], &drive.folder),
        "still where Cradle expects it",
    );

    // Someone copies the folder, keeps a link at the old path and repairs Git.
    let to = drive.folder.join("home");
    copy(&home, &to)?;
    let old = lab.base.join("old");
    let clone = drive.folder.join("clone");
    git(
        &lab.base,
        &[
            "clone",
            "-q",
            main.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    )?;
    fs::write(main.join("later"), "")?;
    commit_all(&main, "After the copy")?;
    refresh(&lab.state)?;
    fs::rename(&home, &old)?;
    symlink(&to, &home)?;
    let new = to.join("shop");
    let fixed = to.join("nested/linked");
    let repair = ["worktree", "repair", fixed.to_str().unwrap()];
    git(&new, &repair)?;
    refused(lab.moved(&approved[0], &clone), "history doesn’t match");
    refused(lab.moved(&approved[0], &new), "history doesn’t match");

    // The stale copy is brought up to date, so nothing is missing from it.
    fs::remove_dir_all(&to)?;
    copy(&old, &to)?;
    let command = format!("git -C {} worktree repair {}", quoted(&new), quoted(&fixed));
    refused(lab.moved(&approved[0], &new), &command);
    git(&new, &repair)?;
    fs::remove_file(&home)?;
    fs::rename(&old, &home)?;
    refused(
        lab.moved(
            &Project {
                root: old.clone(),
                ..approved[0].clone()
            },
            &new,
        ),
        "still in",
    );
    fs::rename(&home, &old)?;
    symlink(&to, &home)?;
    let found = lab.moved(&approved[1], &home.join("shop"))?;
    let view = found.view()?;
    assert_eq!((&view["from"], &view["to"]), (&json!(main), &json!(new)));
    assert_eq!(found.rows.len(), 2);
    assert_eq!(registered(&lab.state)?.len(), 2);
    assert!(
        follow(&lab.state, &home.join("shop")).is_none(),
        "not confirmed"
    );

    commit(&lab.state, &found)?;
    settle(&lab.state, &journal)?;
    settle(&lab.state, &journal)?;
    assert_eq!(repository(&new)?, repo);
    for (before, root) in approved.iter().zip([&new, &fixed]) {
        let now = resolve(&lab.state, root.to_str().unwrap())?;
        assert_eq!(
            now,
            Project {
                root: root.clone(),
                ..before.clone()
            }
        );
        now.verify()?;
        assert!(defaults.matches(&now));
        let (p, s) = journal.grace::<(Project, Value)>(&now.env())?.unwrap();
        assert_eq!((p, s), (now, json!({"private":["db"]})));
    }
    assert_eq!(names(&lab.state, &new.join(".git"))?.0, "shop");
    let saved = registered(&lab.state)?;
    let current = saved.iter().find(|p| p.root == new).unwrap();
    assert!(defaults.removed(&lab.state, current, &saved)?.is_empty());

    // The link works for this project, and for no other alias.
    assert_eq!(follow(&lab.state, &home.join("shop")), Some(new.clone()));
    assert_eq!(
        follow(&lab.state, &home.join("nested/linked")),
        Some(fixed.clone())
    );
    symlink(&to, lab.base.join("alias"))?;
    assert_eq!(follow(&lab.state, &lab.base.join("alias/shop")), None);

    // It is still the same project after the drive is connected again.
    let _other = drive.reconnect(&lab.base)?;
    assert!(saved.iter().all(Project::present));
    let extra = to.join("extra");
    worktree(&new, "extra", &extra)?;
    let extra = Project::discover(&extra)?;
    assert!(extra.compose.same_repository(&current.compose) && defaults.matches(&extra));

    // The copy left behind starts over, with its own data.
    fs::remove_file(&home)?;
    fs::rename(&old, &home)?;
    let copy = Project::discover(&main)?;
    assert!(approved.iter().all(|p| p.identity != copy.identity));
    assert_ne!(repository(&main)?, repo);
    assert!(!copy.compose.same_repository(&current.compose));
    assert_ne!(copy.host, current.host);
    // So does a new repository at the old path.
    fs::rename(&home, &old)?;
    let other = Project::discover(&shop(&home)?)?;
    assert!(!other.compose.same_repository(&current.compose));
    Ok(())
}

#[test]
fn a_move_never_drops_a_worktree_or_takes_over_a_project() -> Result<()> {
    let lab = Lab::new()?;
    let main = shop(&lab.base)?;
    let linked = lab.base.join("linked");
    worktree(&main, "feat", &linked)?;
    let approved = [Project::discover(&main)?, Project::discover(&linked)?];
    for p in &approved {
        lab.approve(p)?;
    }
    let to = lab.base.join("renamed");
    fs::rename(&main, &to)?;
    // The linked worktree stayed, and only its link to Git is out of date.
    refused(lab.moved(&approved[0], &to), "worktree repair");
    git(&to, &["worktree", "repair", linked.to_str().unwrap()])?;
    let away = lab.base.join("away");
    fs::rename(&linked, &away)?;
    refused(lab.moved(&approved[0], &to), "didn’t come along");
    fs::rename(&away, &linked)?;
    let found = lab.moved(&approved[0], &to)?;
    assert_eq!(found.rows.iter().filter(|r| r.from == r.to).count(), 1);

    // An agent may already have added the folder at its new path.
    let early = Project::discover(&to)?;
    lab.approve(&early)?;
    refused(lab.moved(&approved[0], &to), "separate project");
    fs::remove_file(early.config(&lab.state))?;
    commit(&lab.state, &lab.moved(&approved[0], &to)?)?;
    // The manager stopped here. The next one finishes the same move.
    settle(&lab.state, &Journal::open(&lab.state)?)?;
    let saved = registered(&lab.state)?;
    assert!(saved.len() == 2 && saved.iter().all(Project::present));
    // The folder's own name no longer decides what the project is called.
    assert_eq!(Project::discover(&to)?.name, "shop");
    // And back again, over the mark that it left there.
    let away = saved.iter().find(|p| p.root == to).unwrap();
    fs::rename(&to, &main)?;
    git(&main, &["worktree", "repair", linked.to_str().unwrap()])?;
    commit(&lab.state, &lab.moved(away, &main)?)?;
    settle(&lab.state, &Journal::open(&lab.state)?)?;
    let mut back = registered(&lab.state)?;
    back.sort_by_key(|p| p.root != main);
    assert_eq!(back, approved);
    assert!(back.iter().all(Project::present));
    Ok(())
}
