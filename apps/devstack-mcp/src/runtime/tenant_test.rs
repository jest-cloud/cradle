//! Real providers on a new, disposable Lighter VM. No client registrations,
//! TLS certificates, existing projects or default Docker contexts are used.
use super::*;
use crate::{compose::Recipe, preview::testing::project};
use std::{fs, process::Command};

struct Disposable;
impl StartJournal for Disposable {
    async fn pending(&self, _: &Pending) -> Result<()> {
        Ok(())
    }
    async fn bind(&self, _: Binding) -> Result<()> {
        Ok(())
    }
}

fn pair(root: &Path) -> Result<[Project; 2]> {
    let primary = root.join("ledger");
    let feature = root.join("invoices");
    fs::create_dir(&primary)?;
    let git = |args: &[&str]| -> Result<()> {
        ensure!(
            Command::new("/usr/bin/git")
                .current_dir(&primary)
                .env_clear()
                .env("HOME", root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("PATH", "/usr/bin:/bin")
                .args([
                    "-c",
                    "user.email=cradle@example.invalid",
                    "-c",
                    "user.name=fixture"
                ])
                .args(args)
                .output()?
                .status
                .success()
        );
        Ok(())
    };
    git(&["init", "-q", "-b", "main"])?;
    git(&["commit", "--allow-empty", "-m", "fixture"])?;
    git(&["worktree", "add", "-b", "invoices", "../invoices"])?;
    Ok([primary, feature].map(|path| {
        let mut p = project("fixture.localhost");
        p.identity = crate::project::hash(path.as_os_str().as_encoded_bytes());
        p.root = path;
        p.compose = Some(Recipe::isolated_recipe());
        p
    }))
}

async fn launch(rt: &mut Runtime, root: &Path, p: &Project) -> Result<BTreeMap<String, String>> {
    Ok(launch_worker(rt, root, p).await?.1)
}
async fn launch_worker(
    rt: &mut Runtime,
    root: &Path,
    p: &Project,
) -> Result<(Worker, BTreeMap<String, String>)> {
    let mut provision = Provision::new(p, &rt.vm, root, &Disposable).await?;
    let w = rt
        .launch_compose(p, Snapshot(BTreeMap::new()), &[], root, &mut provision)
        .await?;
    let env: String = rt
        .vm
        .engine(&["inspect", "--format", "{{json .Config.Env}}", &w.id])
        .await?;
    let values: BTreeMap<String, String> = serde_json::from_str::<Vec<String>>(&env)?
        .into_iter()
        .filter_map(|e| {
            let (k, v) = e.split_once('=')?;
            Some((k.to_owned(), v.to_owned()))
        })
        .collect();
    ensure!(
        !values.contains_key("CRADLE_ADMIN") && !values.contains_key("MONGO_INITDB_ROOT_PASSWORD")
    );
    Ok((w, values))
}

async fn exercise(
    vm: &Machine,
    own: &BTreeMap<String, String>,
    peer: &BTreeMap<String, String>,
    value: &str,
    write: bool,
) -> Result<()> {
    let env = crate::tenants::settings(&[
        ("URI".into(), own["MONGO_URL"].clone()),
        (
            "OTHER".into(),
            peer["MONGO_URL"]
                .split('/')
                .nth(3)
                .unwrap()
                .split('?')
                .next()
                .unwrap()
                .into(),
        ),
        ("CACHE".into(), own["REDIS_URL"].clone()),
        ("PREFIX".into(), own["REDIS_PREFIX"].clone()),
        ("PEER".into(), peer["REDIS_PREFIX"].clone()),
        ("VALUE".into(), value.into()),
        ("WRITE".into(), if write { "yes" } else { "no" }.into()),
    ])?
    .unwrap();
    let file = env.path().to_str().unwrap();
    for (service, command) in [
        (
            "test-mongo",
            &["mongosh", "--nodb", "--quiet", "--norc", "--eval", MONGO][..],
        ),
        ("test-cache", &["sh", "-ec", REDIS][..]),
    ] {
        let mut args = vec!["exec", "--env-file", file, service];
        args.extend(command);
        ensure!(
            vm.engine(&args)
                .await
                .as_deref()
                .is_ok_and(|s| s == "passed"),
            "Namespace verification failed for {service}"
        );
    }
    Ok(())
}

const MONGO: &str = r#"
const e=process.env, local=connect(e.URI), peer=local.getSiblingDB(e.OTHER);
if(e.WRITE==="yes")local.invoices.insertOne({_id:42,footer:e.VALUE});
if(local.invoices.findOne({_id:42}).footer!==e.VALUE)quit(1);
for(const op of [()=>peer.invoices.findOne({_id:42}),()=>peer.invoices.updateOne({_id:42},{$set:{footer:"wrong"}})]) {
    try {op();quit(1)} catch(err){if(err.code!==13)quit(1)}
}
print("passed")
"#;
const REDIS: &str = r#"
r(){ redis-cli --no-auth-warning --raw -u "$CACHE" "$@"; }
denied(){ r "$@" | grep -q '^NOPERM'; }
if [ "$WRITE" = yes ]; then
  r SET "${PREFIX}invoice:42" "$VALUE" | grep -qx OK
  r RPUSH "${PREFIX}queue" "$VALUE" | grep -qx 1
fi
r GET "${PREFIX}invoice:42" | grep -qx "$VALUE"
r LRANGE "${PREFIX}queue" 0 -1 | grep -qx "$VALUE"
denied GET "${PEER}invoice:42"
denied SET "${PEER}invoice:42" wrong
denied GET invoice:42
denied LPUSH "${PEER}queue" wrong
denied LPOP queue
denied PUBLISH "${PEER}events" wrong
denied PUBLISH events wrong
denied FLUSHDB
denied FLUSHALL
denied EVAL "return 1" 0
denied ACL LIST
denied KEYS '*'
log=$(mktemp)
redis-cli --no-auth-warning --raw -u "$CACHE" SUBSCRIBE "${PREFIX}events" >"$log" &
pid=$!
trap 'kill "$pid" 2>/dev/null || true; rm -f "$log"' EXIT
for i in 1 2 3 4 5; do grep -qx subscribe "$log" && break; sleep 0.2; done
r PUBLISH "${PREFIX}events" "$VALUE" | grep -qx 1
for i in 1 2 3 4 5; do grep -qx "$VALUE" "$log" && break; sleep 0.2; done
grep -qx "$VALUE" "$log"
echo passed
"#;

async fn verify_revocation(vm: &Machine, first: &BTreeMap<String, String>) -> Result<()> {
    let old = crate::tenants::settings(&[
        ("OLD_MONGO".into(), first["MONGO_URL"].clone()),
        ("OLD_CACHE".into(), first["REDIS_URL"].clone()),
    ])?
    .unwrap();
    let file = old.path().to_str().unwrap();
    const MONGO_LOGIN: &str = r#"try {connect(process.env.OLD_MONGO);quit(1)} catch (err) {if(err.code!==18) quit(1)} print("revoked")"#;
    let mongo = vm
        .engine(&[
            "exec",
            "--env-file",
            file,
            "test-mongo",
            "mongosh",
            "--nodb",
            "--quiet",
            "--norc",
            "--eval",
            MONGO_LOGIN,
        ])
        .await;
    ensure!(
        mongo.as_deref().is_ok_and(|s| s == "revoked"),
        "Old MongoDB identity should be revoked"
    );
    const CACHE_LOGIN: &str = r#"redis-cli --no-auth-warning -u "$OLD_CACHE" ping 2>&1 | grep -q 'WRONGPASS' && echo revoked"#;
    let redis = vm
        .engine(&[
            "exec",
            "--env-file",
            file,
            "test-cache",
            "sh",
            "-ec",
            CACHE_LOGIN,
        ])
        .await;
    ensure!(
        redis.as_deref().is_ok_and(|s| s == "revoked"),
        "Old Redis identity should be revoked"
    );
    Ok(())
}

// Exercise recovery after a grant has been created on a surviving
// provider, but no endpoint attachment remains to identify the borrower.
async fn interrupted_borrow(
    rt: &Runtime,
    root: &Path,
    live: &Project,
    worker: &Worker,
    borrower: &Project,
) -> Result<()> {
    use crate::{journal::Journal, tenants::Access};
    struct Record(Journal);
    impl StartJournal for Record {
        async fn pending(&self, pending: &Pending) -> Result<()> {
            self.0.put("attempt", pending)
        }
        async fn bind(&self, _: Binding) -> Result<()> {
            anyhow::bail!("Interrupted before binding")
        }
    }

    let binding = rt.binding(root, live, worker, &[]).await?;
    let recipe = borrower.compose.as_ref().unwrap();
    let rows = recipe.plan(borrower, &[]);
    let access = Access::new(root, borrower, &rows)?;
    let file = access.env(recipe, "web", Vec::new())?.unwrap();
    let creds = fs::read_to_string(file.path())?
        .lines()
        .map(|line| {
            let (name, value) = line.split_once('=').unwrap();
            (name.to_string(), value.to_string())
        })
        .collect::<BTreeMap<_, _>>();
    {
        let journal = Record(Journal::open(root)?);
        let mut start = Provision::new(borrower, &rt.vm, root, &journal).await?;
        let network = start.network(&rt.vm, &[]).await?;
        for row in rows {
            if let Some(account) = access.account(&row.service) {
                let id = &binding.containers[&row.key];
                start.borrow(&row.key, id, account.grant()).await?;
                rt.vm.engine(&["network", "connect", &network, id]).await?;
                account.provision(&rt.vm, id).await?;
                rt.vm
                    .engine(&["network", "disconnect", &network, id])
                    .await?;
            }
        }
    }
    // Reopen the actual encrypted pending record. A second recovery pass
    // must tolerate both the removed network and the already-revoked user.
    let pending = Journal::open(root)?.read::<Pending>()?.pop().unwrap().1;
    let expected = binding.containers.values().cloned().collect();
    for _ in 0..2 {
        provision::rollback(
            root,
            &rt.vm,
            &[(borrower, &pending)],
            &[(live, &binding)],
            &expected,
            &BTreeMap::new(),
        )
        .await?;
        verify_revocation(&rt.vm, &creds).await?;
        binding.verify(&rt.vm, live, root).await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "Needs a private Lighter VM, Docker CLI and access to pinned images"]
async fn scoped_compose_worktrees() -> Result<()> {
    let target = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .canonicalize()?;
    let temp = tempfile::tempdir_in(target)?;
    let root = temp.path();
    let [a, b] = pair(root)?;
    let storage = root.join("engine");
    fs::create_dir(&storage)?;
    let archive = std::env::var_os("CRADLE_TEST_LIGHTER_ARCHIVE").map(PathBuf::from);
    let mut runtime = Runtime {
        vm: Machine::managed(archive.as_deref(), storage).await?,
        grace: Default::default(),
        compose: Default::default(),
        active: BTreeMap::new(),
        web_networks: BTreeMap::new(),
    };
    let result = async {
        let (worker, first) = launch_worker(&mut runtime, root, &a).await?;
        interrupted_borrow(&runtime, root, &a, &worker, &b).await?;
        let second = launch(&mut runtime, root, &b).await?;
        ensure!(
            first["MONGO_URL"] != second["MONGO_URL"]
                && first["REDIS_PREFIX"] != second["REDIS_PREFIX"]
        );
        exercise(&runtime.vm, &first, &second, "main", true).await?;
        exercise(&runtime.vm, &second, &first, "feature", true).await?;
        runtime.stop_compose(&a).await?;
        verify_revocation(&runtime.vm, &first).await?;
        exercise(&runtime.vm, &second, &first, "feature", false).await?;
        runtime.stop_compose(&b).await?;
        let awake = launch(&mut runtime, root, &a).await?;
        exercise(&runtime.vm, &awake, &second, "main", false).await?;
        runtime.stop_compose(&a).await?;
        let group = crate::datasets::pair(&a, &b)?;
        crate::datasets::save(root, &[group])?;
        let paired_a = launch(&mut runtime, root, &a).await?;
        let paired_b = launch(&mut runtime, root, &b).await?;
        ensure!(
            paired_a["REDIS_PREFIX"] == paired_b["REDIS_PREFIX"]
                && paired_a["REDIS_URL"] != paired_b["REDIS_URL"]
                && paired_a["MONGO_URL"] != paired_b["MONGO_URL"]
        );
        exercise(&runtime.vm, &paired_a, &second, "common", true).await?;
        exercise(&runtime.vm, &paired_b, &first, "common", false).await?;
        runtime.stop_compose(&a).await?;
        runtime.stop_compose(&b).await?;
        crate::datasets::save(root, &[])?;
        let private_again = launch(&mut runtime, root, &b).await?;
        exercise(&runtime.vm, &private_again, &paired_a, "feature", false).await?;
        runtime.stop_compose(&b).await?;
        anyhow::Ok(())
    }
    .await;
    runtime.vm.finish()?;
    result
}
