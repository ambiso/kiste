use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct Project {
    _temp: tempfile::TempDir,
    root: PathBuf,
    store: PathBuf,
    state: PathBuf,
}

impl Project {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let store = temp.path().join("object store");
        let state = temp.path().join("state");
        fs::create_dir_all(root.join("assets")).unwrap();
        fs::create_dir(&store).unwrap();
        let project = Self {
            _temp: temp,
            root,
            store,
            state,
        };
        project.ok(&["init", "local", project.store.to_str().unwrap()]);
        project
    }

    fn kiste_at(&self, cwd: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_kiste"))
            .current_dir(cwd)
            .env("XDG_CACHE_HOME", self.state.join("cache"))
            .env("XDG_DATA_HOME", self.state.join("data"))
            .env("LOCALAPPDATA", &self.state)
            .env("APPDATA", &self.state)
            .args(args)
            .output()
            .unwrap()
    }

    fn kiste(&self, args: &[&str]) -> Output {
        self.kiste_at(&self.root, args)
    }

    fn ok(&self, args: &[&str]) -> Output {
        success(self.kiste(args))
    }

    fn asset(&self, path: &str, bytes: &[u8]) {
        let path = self.root.join("assets").join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn lock(&self) -> Vec<u8> {
        fs::read(self.root.join("kiste.lock")).unwrap()
    }

    fn checkout(&self, lock: &[u8]) {
        fs::write(self.root.join("kiste.lock"), lock).unwrap();
    }
}

fn success(output: Output) -> Output {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn rejects(result: Output, expected: &str) {
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        !result.status.success() && stderr.contains(expected),
        "{stderr}"
    );
}

#[test]
fn init_requires_a_backend_and_defaults_bare_nextcloud_hosts_to_https() {
    let project = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_kiste"))
            .current_dir(project.path())
            .env("XDG_CACHE_HOME", state.path().join("cache"))
            .env("XDG_DATA_HOME", state.path().join("data"))
            .env("LOCALAPPDATA", state.path())
            .env("APPDATA", state.path())
            .args(args)
            .output()
            .unwrap()
    };
    rejects(run(&["init"]), "Storage backends:");
    rejects(
        run(&["init", "nextcloud", "--server", "cloud.example.invalid"]),
        "--remote-directory",
    );
    rejects(
        run(&[
            "init",
            "nextcloud",
            "--server",
            "http://127.0.0.1",
            "--remote-directory",
            "Assets",
        ]),
        "requires HTTPS",
    );
    assert!(!project.path().join("kiste.ncl").exists());
    assert!(!project.path().join("kiste.lock").exists());

    success(run(&[
        "init",
        "nextcloud",
        "--server",
        "cloud.example.invalid:8443/cloud",
        "--remote-directory",
        "Assets",
        "--root",
        "models",
    ]));
    let config = fs::read_to_string(project.path().join("kiste.ncl")).unwrap();
    assert!(config.contains("type = 'nextcloud"));
    assert!(config.contains("server = \"https://cloud.example.invalid:8443/cloud\""));
    assert!(config.contains("roots = [\"models\"]"));
}

#[test]
fn revisions_dirty_files_deletions_and_offline_cache() {
    let project = Project::new();
    project.asset("world", &[b'a'; 8192]);
    project.asset("empty", b"");
    project.ok(&["add", "assets"]);
    let old = project.lock();
    let chunk_dir = project.store.join("objects/kiste-v1/chunks");
    let shard = fs::read_dir(&chunk_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let chunk = fs::read(fs::read_dir(shard).unwrap().next().unwrap().unwrap().path()).unwrap();
    assert_eq!(chunk[0], 1);
    assert!(chunk.len() < 8192);

    project.asset("world", &[b'b'; 8192]);
    project.ok(&["add", "assets/world"]);
    let new = project.lock();
    project.checkout(&old);
    project.ok(&["sync", "--offline"]);
    assert_eq!(
        fs::read(project.root.join("assets/world")).unwrap(),
        vec![b'a'; 8192]
    );
    assert!(
        fs::read(project.root.join("assets/empty"))
            .unwrap()
            .is_empty()
    );
    project.checkout(&new);
    project.ok(&["sync", "--offline"]);
    assert_eq!(
        fs::read(project.root.join("assets/world")).unwrap(),
        vec![b'b'; 8192]
    );
}

#[test]
fn transitions_and_stale_add_are_safe() {
    let p = Project::new();
    p.asset("world", b"old");
    p.asset("untracked", b"keep me");
    p.ok(&["add", "assets/world"]);
    let old = p.lock();
    p.ok(&["rm", "assets/world"]);
    assert_eq!(fs::read(p.root.join("assets/world")).unwrap(), b"old");
    fs::remove_file(p.root.join("assets/world")).unwrap();
    p.asset("world/new", b"new");
    success(p.kiste_at(&p.root.join("assets"), &["add", "world/new"]));
    let new = p.lock();
    p.checkout(&old);
    rejects(p.kiste(&["add", "assets/world/new"]), "previous checkout");
    p.ok(&["sync", "--offline"]);
    assert_eq!(fs::read(p.root.join("assets/world")).unwrap(), b"old");
    assert_eq!(
        fs::read(p.root.join("assets/untracked")).unwrap(),
        b"keep me"
    );

    p.checkout(&new);
    p.asset("world", b"unsaved");
    rejects(p.kiste(&["sync", "--offline"]), "discard local changes");
    assert_eq!(fs::read(p.root.join("assets/world")).unwrap(), b"unsaved");
    p.asset("world", b"old");
    p.ok(&["sync", "--offline"]);
    assert_eq!(fs::read(p.root.join("assets/world/new")).unwrap(), b"new");
    fs::remove_file(p.root.join("assets/world/new")).unwrap();
    rejects(p.kiste(&["sync", "--offline"]), "deleted-locally");
    p.ok(&["sync", "--offline", "--restore-missing"]);
    p.ok(&["gc", "--local", "--execute"]);
    fs::remove_file(p.root.join("assets/world/new")).unwrap();
    rejects(
        p.kiste(&["sync", "--restore-missing", "--offline"]),
        "verified cache",
    );
    p.ok(&["sync", "--restore-missing"]);
    p.ok(&["verify"]);
    rejects(p.kiste(&["verify", "--clean"]), "assets/untracked");
}

fn git(root: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "user.name=Kiste Fixture",
            "-c",
            "user.email=kiste@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=.git/kiste-test-hooks",
        ])
        .args(args)
        .output()
        .unwrap()
}

fn commit(p: &Project, message: &str) {
    success(git(&p.root, &["add", "kiste.ncl", "kiste.lock"]));
    success(git(&p.root, &["commit", "-qm", message]));
}

#[test]
fn gc_preserves_git_history_and_requires_explicit_scope() {
    let p = Project::new();
    success(git(&p.root, &["init", "-q"]));
    commit(&p, "Initialize");
    p.asset("historical", b"old bytes");
    p.ok(&["add", "assets/historical"]);
    let historical_lock = p.lock();
    commit(&p, "Record old asset");
    p.ok(&["rm", "assets/historical"]);
    commit(&p, "Remove old asset from checkout");
    p.asset("orphan", b"unpublished object");
    p.ok(&["add", "assets/orphan"]);
    p.ok(&["rm", "assets/orphan"]);
    rejects(p.kiste(&["gc", "--remote"]), "historical retention roots");
    rejects(
        p.kiste(&["gc", "--remote", "--git-ref", "HEAD", "--execute"]),
        "--maintenance",
    );

    let out = p.ok(&[
        "gc",
        "--remote",
        "--git-ref",
        "HEAD",
        "--grace-hours",
        "0",
        "--json",
    ]);
    let plan: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(plan["roots"]["git_commits_scanned"], 3);
    assert_eq!(plan["candidates"].as_array().unwrap().len(), 2);
    p.ok(&[
        "gc",
        "--remote",
        "--git-ref",
        "HEAD",
        "--grace-hours",
        "0",
        "--execute",
        "--maintenance",
    ]);
    let after = p.ok(&[
        "gc",
        "--remote",
        "--git-ref",
        "HEAD",
        "--grace-hours",
        "0",
        "--json",
    ]);
    let after: serde_json::Value = serde_json::from_slice(&after.stdout).unwrap();
    assert!(after["candidates"].as_array().unwrap().is_empty());
    p.checkout(&historical_lock);
    p.ok(&["verify", "--remote"]);
    p.ok(&["gc", "--local", "--execute"]);
    fs::remove_file(p.root.join("assets/historical")).unwrap();
    p.ok(&["sync"]);
    assert_eq!(
        fs::read(p.root.join("assets/historical")).unwrap(),
        b"old bytes"
    );
}

#[test]
fn config_is_nickel_and_imports_are_rejected() {
    let p = Project::new();
    let config = p.root.join("kiste.ncl");
    let initial = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        format!(
            "let managed = (std.deserialize 'Yaml (std.serialize 'Yaml {{ root = \"assets\" }})).root in {}",
            initial.replace("[\"assets\"]", "[managed]")
        ),
    )
    .unwrap();
    p.ok(&["status"]);
    fs::write(
        &config,
        format!("let unused = import \"forbidden.txt\" in {initial}"),
    )
    .unwrap();
    rejects(p.kiste(&["status"]), "Nickel imports are disabled");
    fs::write(
        &config,
        format!(r#"let unused = "string %{{import "forbidden.txt" as 'Text}}" in {initial}"#),
    )
    .unwrap();
    rejects(p.kiste(&["status"]), "Nickel imports are disabled");
    fs::write(&config, initial).unwrap();

    let hash = format!("sha256:{}", "0".repeat(64));
    p.checkout(
        format!(r#"{{"version":1,"tree":{{"assets":{{"é":"{hash}","é":"{hash}"}}}}}}"#).as_bytes(),
    );
    rejects(p.kiste(&["sync"]), "colliding name");
    p.checkout(
        format!(r#"{{"version":1,"tree":{{"assets":{{"x":"{hash}","x":"{hash}"}}}}}}"#).as_bytes(),
    );
    rejects(p.kiste(&["sync"]), "duplicate");
    p.checkout(
        format!(r#"{{"version":1,"tree":{{"assets":{{"CoM¹.log":"{hash}"}}}}}}"#).as_bytes(),
    );
    rejects(p.kiste(&["sync"]), "reserved Windows");
    p.checkout(b"<<<<<<< conflict");
    rejects(p.kiste(&["sync"]), "VCS conflict");
}

#[cfg(unix)]
#[test]
fn managed_symlinks_are_rejected() {
    let p = Project::new();
    std::os::unix::fs::symlink(p.root.join("kiste.lock"), p.root.join("assets/link")).unwrap();
    rejects(p.kiste(&["add", "assets/link"]), "symlink");
    rejects(p.kiste(&["sync"]), "symlink");
}

#[test]
fn disjoint_lockfile_edits_merge_in_git_and_jujutsu() {
    let p = Project::new();
    fs::write(p.root.join(".gitignore"), "/assets/\n").unwrap();
    success(git(&p.root, &["init", "-q"]));
    success(git(&p.root, &["add", ".gitignore"]));
    p.asset("left/example", b"old left");
    p.asset("right/example", b"old right");
    p.ok(&["add", "assets"]);
    commit(&p, "Base");
    let base = String::from_utf8(success(git(&p.root, &["rev-parse", "HEAD"])).stdout).unwrap();
    success(git(&p.root, &["switch", "-qc", "kiste-left-fixture"]));
    p.asset("left/example", b"new left");
    p.ok(&["add", "assets/left"]);
    commit(&p, "Change left");
    let left = String::from_utf8(success(git(&p.root, &["rev-parse", "HEAD"])).stdout).unwrap();
    success(git(
        &p.root,
        &["switch", "-qc", "kiste-right-fixture", base.trim()],
    ));
    p.asset("right/example", b"new right");
    p.ok(&["add", "assets/right"]);
    commit(&p, "Change right");
    let right = String::from_utf8(success(git(&p.root, &["rev-parse", "HEAD"])).stdout).unwrap();
    success(git(
        &p.root,
        &["merge", "--no-commit", "--no-ff", "kiste-left-fixture"],
    ));
    let merged = p.lock();
    p.ok(&["verify", "--remote"]);
    p.ok(&["verify", "--clean"]);
    success(git(&p.root, &["merge", "--abort"]));

    let jj = |args: &[&str]| {
        Command::new("jj")
            .current_dir(&p.root)
            .env("JJ_CONFIG", p.state.join("jj.toml"))
            .args([
                "--config",
                "user.name='Kiste Fixture'",
                "--config",
                "user.email='kiste@example.invalid'",
            ])
            .args(args)
            .output()
    };
    fs::create_dir_all(&p.state).unwrap();
    fs::write(p.state.join("jj.toml"), "").unwrap();
    match jj(&["git", "init", "--colocate"]) {
        Ok(output) => {
            success(output);
            success(jj(&["new", left.trim(), right.trim(), "-m", "Merge edits"]).unwrap());
            assert_eq!(p.lock(), merged);
            p.ok(&["verify", "--clean"]);
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => panic!("{err}"),
    }
}
