//! Local desktop only. The bridge selects the two destination filenames.
//! Bind confirmation to the selected directory, original bytes and proposal.
use crate::{
    compose::catalog,
    project::{self, hash, read_file},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::MetadataExt, path::Path};

pub fn edit(state: &Path, args: &[String]) -> Result<Value> {
    let arg = |i: usize| {
        args.get(i)
            .map(String::as_str)
            .context("Missing configuration input")
    };
    let machine = match arg(0)? {
        "machine" => true,
        "project" => false,
        _ => anyhow::bail!("Choose project or machine"),
    };
    let (base, file) = if machine {
        (state.to_path_buf(), "machine.toml")
    } else {
        let selected = project::family::primary(Path::new(arg(1)?))?.0;
        ensure!(
            selected == project::checkout_root(&selected)?
                && (crate::profile::Profile::load(state, &selected)?.is_some()
                    || crate::compose::file(&selected).is_ok()),
            "Choose the Git root that holds the Compose file"
        );
        (selected, "cradle.toml")
    };
    let local = if machine {
        None
    } else {
        crate::profile::Profile::load(state, &base)?
    };
    let path = if machine {
        base.join(file)
    } else if let Some(profile) = &local {
        profile.folder.join(file)
    } else {
        project::family::Defaults::policy_path(state, &base, true)?
            .context("Missing project directory")?
    };
    let output = path.parent().context("Missing configuration directory")?;
    let meta = output.symlink_metadata()?;
    ensure!(meta.is_dir());
    let key = if machine {
        "machine".into()
    } else {
        project::repository(&base)?
    };
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state.join("configuration.lock"))?;
    let _lock = crate::file_lock::FileLock::try_acquire(lock)
        .context("Another configuration is being saved")?;
    let original = match path.symlink_metadata() {
        Ok(m) => {
            ensure!(
                m.is_file() && m.len() <= 65536,
                "Select a regular TOML file under 64 KiB"
            );
            Some(String::from_utf8(read_file(output, Path::new(file))?)?)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let inherited =
        if !machine && local.is_none() && original.is_none() && base.join(file).try_exists()? {
            Some(String::from_utf8(read_file(&base, Path::new(file))?)?)
        } else {
            None
        };
    let revision = hash(serde_json::to_vec(&(
        &path,
        &key,
        meta.dev(),
        meta.ino(),
        &original,
        &inherited,
    ))?);
    let mut view = json!({"kind":"configuration","machine":machine,"path":path,"original":original,"revision":revision});
    if args.len() == 2 {
        let draft = if let Some(s) = original.or(inherited) {
            s
        } else if machine {
            catalog::EXAMPLE.to_owned()
        } else {
            let p = project::Project::discover(&base)?;
            let r = p.compose;
            format!(
                "version = 1\nproject = {:?}\ncompose = [{:?}]\nentrypoints = [{:?}]\n\n[services.{}]\nscope = \"worktree\"\nport = {}\n",
                p.name, r.file, r.web, r.web, r.port
            )
        };
        view["draft"] = json!(draft);
        return Ok(view);
    }
    let next = arg(3)?;
    ensure!(
        revision == arg(2)?,
        "Configuration changed on disk. Reopen and compare before saving."
    );
    ensure!(
        !next.is_empty() && next.len() <= 65536 && !next.contains('\0'),
        "Choose up to 64 KiB of TOML"
    );
    let snapshot = if machine {
        catalog::validate(next)?;
        String::new()
    } else {
        let model = match &local {
            Some(p) => p.yaml.clone(),
            None => String::from_utf8(read_file(&base, Path::new(crate::compose::file(&base)?))?)?,
        };
        let primary = String::from_utf8(project::git(
            &base,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?)?;
        let name = project::compose_name(
            Path::new(primary.trim_end())
                .parent()
                .context("Missing repository")?,
        )?;
        let mut recipe = catalog::discover(
            &model,
            Some(next),
            &name,
            &key,
            &crate::compose::settings::Settings::load(&base)?,
        )?;
        if let Some(p) = &local {
            p.bind(&mut recipe);
        }
        let live = recipe.capture_using(&base, local.as_ref())?;
        hash(serde_json::to_vec(&(&model, &recipe, live))?)
    };
    let approval = hash(serde_json::to_vec(&(&revision, next, snapshot))?);
    view["draft"] = json!(next);
    view["approval"] = json!(approval);
    if args.len() > 4 {
        ensure!(
            arg(4)? == approval,
            "The proposal, dependency or source changed. Review again."
        );
        ensure!(original.as_deref() != Some(next), "No changes to save");
        if let Some(previous) = original {
            ensure!(
                String::from_utf8(read_file(output, Path::new(file))?)? == previous,
                "File changed. Review again."
            );
            project::atomic(&path, next.as_bytes())?;
        } else {
            use std::io::Write;
            let mut tmp = tempfile::NamedTempFile::new_in(output)?;
            tmp.write_all(next.as_bytes())?;
            tmp.as_file().sync_all()?;
            tmp.persist_noclobber(&path)?;
        }
        view["saved"] = json!(true);
    }
    Ok(view)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn project_editor_leaves_git_and_inherited_policy_untouched() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let state = temp.path().canonicalize()?;
        let root = state.join("shop");
        fs::create_dir(&root)?;
        project::git(&root, &["init", "-q", "-b", "main"])?;
        fs::write(
            root.join("compose.yaml"),
            "services:\n  web: {image: nginx, ports: ['80']}\n",
        )?;
        let mut args = vec!["project".into(), root.to_str().unwrap().into()];
        let draft = edit(&state, &args)?;
        let target = Path::new(draft["path"].as_str().unwrap());
        assert!(target.starts_with(state.join(".cradle/projects")));
        args.push(draft["revision"].as_str().unwrap().into());
        args.push(draft["draft"].as_str().unwrap().into());
        let preview = edit(&state, &args)?;
        args.push(preview["approval"].as_str().unwrap().into());
        fs::write(root.join("cradle.toml"), "# concurrent edit")?;
        assert!(edit(&state, &args).is_err());
        fs::remove_file(root.join("cradle.toml"))?;
        assert_eq!(edit(&state, &args)?["saved"], true);
        assert!(target.is_file() && !root.join("cradle.toml").exists());
        assert!(edit(&state, &args).is_err());
        Ok(())
    }
    #[test]
    fn catalog_requires_an_exact_preview_and_rejects_races() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let state = temp.path();
        let file = state.join("machine.toml");
        let mut args = vec!["machine".into(), "".into()];
        let draft = edit(state, &args)?;
        args.extend([
            draft["revision"].as_str().unwrap().into(),
            catalog::EXAMPLE.into(),
        ]);
        let preview = edit(state, &args)?;
        assert!(!file.exists());
        args.push("stale".into());
        assert!(edit(state, &args).is_err());
        args[4] = preview["approval"].as_str().unwrap().into();
        args[3].push('\n');
        assert!(edit(state, &args).is_err());
        args[3].pop();
        assert_eq!(edit(state, &args)?["saved"], true);
        assert!(edit(state, &args).is_err());
        assert_eq!(fs::read_to_string(file)?, catalog::EXAMPLE);
        Ok(())
    }
}
