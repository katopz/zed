use super::*;

/// A job's private checkout and the repo it belongs to.
#[derive(Debug)]
pub(super) struct Worktree {
    pub(super) repo: PathBuf,
    pub(super) path: PathBuf,
}

impl Worktree {
    // An explicit suffix, not `Path::with_extension`: repo names may carry
    // dots (`validate_name` allows them) and with_extension would rewrite
    // everything after the last one instead of appending.
    fn target_dir(&self) -> PathBuf {
        worktree_target_dir(&self.path)
    }
}

fn worktree_target_dir(path: &Path) -> PathBuf {
    let mut path = path.to_path_buf();
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.set_file_name(format!("{name}.target"));
    path
}

/// How long the resolvability probe may take. Git on a rig whose disk is busy
/// has needed up to 8 s for one clone, and a mirrored job asks 13 of them.
fn resolve_timeout(targets: usize) -> Duration {
    Duration::from_secs(20 + 10 * targets as u64)
}

/// The `rig status` suffix for a mirrored job, appended to its title: `, mirror:
/// 2 siblings`. Empty without a mirror, so a plain line is byte-identical.
pub(super) fn mirror_column(mirror: Option<&str>) -> String {
    let count = mirror.map_or(0, |mirror| {
        mirror
            .split(',')
            .filter(|entry| !entry.trim().is_empty())
            .count()
    });
    match count {
        0 => String::new(),
        1 => ", mirror: 1 sibling".to_string(),
        count => format!(", mirror: {count} siblings"),
    }
}

/// Everything a job's worktree flag bought it: the primary checkout, the
/// sibling checkouts a `--mirror` pinned beside it, and — for a mirror — the
/// per-job root they all live under. The primary's `repo`/`path` sit directly
/// on the handle because every consumer (cwd, target dir, log line) wants the
/// primary and only cleanup walks the siblings.
#[derive(Debug)]
pub(super) struct Checkout {
    pub(super) repo: PathBuf,
    pub(super) path: PathBuf,
    /// Mirrored siblings in declared order: what was asked, and where it landed.
    pub(super) siblings: Vec<(mirror::Target, Worktree)>,
    /// The per-job mirror root, which is also the job's cwd. `None` is the
    /// issue-087 beside-repo layout.
    pub(super) root: Option<PathBuf>,
}

/// Resolves `revision` (`HEAD` or a pinned sha) inside `repo`, full oid or
/// an error — the sentinel never guesses.
// agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
#[allow(clippy::disallowed_methods)]
fn rev_parse(repo: &Path, revision: &str) -> Result<String> {
    let output = crate::command("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--verify", revision])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    anyhow::ensure!(
        output.status.success() && !sha.is_empty(),
        "git rev-parse --verify {revision} failed in {}",
        repo.display()
    );
    Ok(sha)
}

/// The wrong-tree sentinel over ONE tree (sprint!326 T3): its HEAD must be
/// exactly the spec row's revision, proven in the tree itself — never
/// assumed from a successful `git worktree add`. Fail-closed: a tree that
/// cannot prove its HEAD, or a pin that does not resolve inside it, is a
/// refusal. A mismatch names both shas.
fn verify_pinned(tree: &Path, row: &str, sha: &str) -> Result<String> {
    let head = rev_parse(tree, "HEAD").map_err(|error| {
        anyhow!(
            "{row}: the executed tree {} cannot prove its HEAD ({error:#}) — refusing",
            tree.display()
        )
    })?;
    let pinned = rev_parse(tree, &format!("{sha}^{{commit}}")).map_err(|error| {
        anyhow!("{row}: pinned revision {sha} does not resolve in the executed tree ({error:#}) — refusing")
    })?;
    anyhow::ensure!(
        head == pinned,
        "{row}: WRONG TREE — spec pins {sha} ({pinned}) but the executed tree's HEAD is {head}; \
         refusing (sprint!326 T3, the green-over-a-foreign-clone laundering class)"
    );
    Ok(head)
}

impl Checkout {
    /// The wrong-tree sentinel (sprint!326 T3) over the whole checkout: the
    /// primary and every mirrored sibling must sit at their spec row's
    /// revision. Returns one `repo @ full-sha` line per verified tree, for
    /// the job log's run context.
    pub(super) fn verify(&self, primary: &mirror::Target) -> Result<Vec<String>> {
        let mut verified = vec![format!(
            "{} @ {}",
            primary.repo,
            verify_pinned(&self.path, &primary.to_string(), &primary.sha)?
        )];
        for (target, worktree) in &self.siblings {
            verified.push(format!(
                "{} @ {}",
                target.repo,
                verify_pinned(&worktree.path, &target.to_string(), &target.sha)?
            ));
        }
        Ok(verified)
    }

    /// Every worktree this job owns, primary first. The primary is
    /// materialized from this handle's own `repo`/`path` (two path clones,
    /// once per cleanup) because the handle keeps them flattened.
    fn worktrees(&self) -> impl Iterator<Item = Worktree> + '_ {
        std::iter::once(Worktree {
            repo: self.repo.clone(),
            path: self.path.clone(),
        })
        .chain(self.siblings.iter().map(|(_, worktree)| Worktree {
            repo: worktree.repo.clone(),
            path: worktree.path.clone(),
        }))
    }

    /// `CARGO_TARGET_DIR` for a build in the primary.
    pub(super) fn target_dir(&self) -> PathBuf {
        worktree_target_dir(&self.path)
    }

    /// `<repo>=<target dir>` per worktree, primary first — how a gate script
    /// finds a sibling's own target dir when it builds inside that sibling.
    fn target_dirs(&self) -> Vec<(String, PathBuf)> {
        let primary_name = self
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        std::iter::once((primary_name, self.target_dir()))
            .chain(
                self.siblings
                    .iter()
                    .map(|(target, worktree)| (target.repo.clone(), worktree.target_dir())),
            )
            .collect()
    }

    /// [`Self::target_dirs`] as one `repo=<dir>` line, space-separated.
    pub(super) fn target_dirs_env(&self) -> String {
        self.target_dirs()
            .into_iter()
            .map(|(repo, dir)| format!("{repo}={}", dir.display()))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Fetches (best-effort) then adds a detached worktree of `repo_path` at
/// `path`, checked out at `sha`.
// agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
#[allow(clippy::disallowed_methods)]
fn add_worktree(repo_path: &Path, path: &Path, sha: &str) -> Result<()> {
    // The 2026-11-15 bmo lesson: a job queued at a just-pushed sha fails
    // `git worktree add` when this clone has not fetched since the push.
    // A repo whose remote is down still works for the shas it already has.
    crate::command("git")
        .arg("-C")
        .arg(repo_path)
        .args(["fetch", "--quiet", "origin"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok();
    let status = crate::command("git")
        .arg("-C")
        .arg(repo_path)
        .args(["worktree", "add", "--detach"])
        .arg(path)
        .arg(sha)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    anyhow::ensure!(
        status.success(),
        "git worktree add {sha} failed in {}",
        repo_path.display()
    );
    Ok(())
}

/// Removes each worktree from its repo's registry and disk, with its target
/// dir. Best-effort throughout: a cleanup failure must not mask the job's
/// own outcome, and leftover debris is refused by name on the next clash.
// agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
#[allow(clippy::disallowed_methods)]
fn remove_worktrees(worktrees: impl IntoIterator<Item = Worktree>) {
    for worktree in worktrees {
        let git = |args: &[&str]| {
            let mut command = crate::command("git");
            command
                .arg("-C")
                .arg(&worktree.repo)
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            command
        };
        // Run inside the source repo: outside it git refuses, and the
        // worktree stays registered after its folder is gone.
        git(&["worktree", "remove", "--force"])
            .arg(&worktree.path)
            .status()
            .ok();
        fs::remove_dir_all(&worktree.path).ok();
        fs::remove_dir_all(worktree.target_dir()).ok();
        git(&["worktree", "prune"]).status().ok();
    }
}

/// The isolation guarantee (issue 095, condition 2): every `path` dep the
/// primary's manifest names must stay inside what the job pinned. In a
/// mirror that means the root; in a plain 087 worktree there IS no pin —
/// the dep would silently resolve to the LIVE sibling checkout beside the
/// worktree, and the build would launder whatever dirty tree sits there
/// (sprint!326 T2: the re-hit jobs died ENOENT on the old layout; the 087
/// layout turned the same job into a silent wrong-tree build). Either way
/// the row must be declared, so the runner stages it at its own sha.
fn ensure_isolated(
    root: Option<&Path>,
    primary_path: &Path,
    primary_repo: &str,
    siblings: &[mirror::Target],
) -> Result<()> {
    // A repo without a Cargo.toml (not Rust) has no path deps to check.
    let manifest = match fs::read_to_string(primary_path.join("Cargo.toml")) {
        Ok(manifest) => manifest,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("reading the primary's Cargo.toml"),
    };
    match mirror::undeclared_path_dep(&manifest, primary_repo, siblings) {
        None => Ok(()),
        Some(name) => match root {
            Some(_) => bail!(
                "undeclared sibling {name:?}: {}'s Cargo.toml has a path dep that leaves the \
                 mirror — add {name}@<sha> to ONE comma-separated --mirror flag (issue 095; \
                 repeated --mirror flags append since sprint!430, older CLIs keep the last)",
                primary_path.display()
            ),
            None => bail!(
                "undeclared sibling {name:?}: {}'s Cargo.toml has a path dep that would resolve \
                 to the LIVE {name} checkout beside this worktree, unpinned — declare it with \
                 --mirror {name}@<sha> (ONE comma-separated flag) so the runner stages it at \
                 that sha (sprint!326 T2)",
                primary_path.display()
            ),
        },
    }
}

/// The transitive closure check (issue 160): every manifest of every
/// staged tree — the primary's and each declared sibling's roots, their
/// `members`, and every within-tree path-dep target — must resolve inside
/// what the job pinned. One refusal names the WHOLE missing list, and it
/// fires before the job's preflight or command can burn a rig window.
fn ensure_mirror_closure(
    root: Option<&Path>,
    primary_path: &Path,
    primary_repo: &str,
    siblings: &[mirror::Target],
    staged: &[(String, PathBuf)],
) -> Result<()> {
    // Seeds: every tree's root manifest, then the member manifests its
    // `members` list names. A tree without a Cargo.toml is not Rust and has
    // nothing to check (the same shape `ensure_isolated` reads).
    let mut seeds: Vec<String> = Vec::new();
    for (repo, dir) in staged {
        let text = match fs::read_to_string(dir.join("Cargo.toml")) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).context(format!("reading {repo}'s Cargo.toml")),
        };
        seeds.push(repo.clone());
        let excludes = mirror::workspace_excludes(&text);
        for member in mirror::workspace_members(&text) {
            match member {
                mirror::WorkspaceMember::Path(rel) => {
                    // A member may legally spell its own manifest file.
                    let rel = rel.strip_suffix("/Cargo.toml").unwrap_or(&rel);
                    if !excludes.iter().any(|excluded| excluded == rel) {
                        seeds.push(format!("{repo}/{rel}"));
                    }
                }
                mirror::WorkspaceMember::StarDir(dir_rel) => {
                    let mut children: Vec<String> = match fs::read_dir(dir.join(&dir_rel)) {
                        Ok(entries) => entries
                            .filter_map(|entry| entry.ok())
                            .filter(|entry| entry.path().is_dir())
                            .filter_map(|entry| entry.file_name().into_string().ok())
                            .filter(|name| {
                                dir.join(&dir_rel).join(name).join("Cargo.toml").is_file()
                            })
                            .collect(),
                        // A glob naming no directory globs to nothing;
                        // cargo accepts that, so the walk does too.
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                        Err(error) => {
                            return Err(error).context(format!("enumerating {repo}/{dir_rel}"));
                        }
                    };
                    // read_dir order is the OS's; the walk must be
                    // deterministic.
                    children.sort();
                    for name in children {
                        let rel = format!("{dir_rel}/{name}");
                        if !excludes.iter().any(|excluded| excluded == &rel) {
                            seeds.push(format!("{repo}/{rel}"));
                        }
                    }
                }
                mirror::WorkspaceMember::WideGlob(glob) => bail!(
                    "{repo}'s members list spells {glob:?}; this walk cannot enumerate a wide glob, so the mirror closure cannot be proven — spell its members explicitly (issue 160)"
                ),
            }
        }
    }
    // The reader over the staged bytes: an anchor's first component names
    // the tree, the rest is the path inside it. A plain worktree has one
    // tree — the primary.
    let tree_base = |repo: &str| -> Option<PathBuf> {
        match root {
            Some(mirror_root) => Some(mirror_root.join(repo)),
            None => (repo == primary_repo).then(|| primary_path.to_path_buf()),
        }
    };
    let mut read_manifest = |anchor: &str| -> Option<String> {
        let (repo, rest) = match anchor.split_once('/') {
            Some((repo, rest)) => (repo, Some(rest)),
            None => (anchor, None),
        };
        let base = tree_base(repo)?;
        let path = match rest {
            Some(rest) => base.join(rest).join("Cargo.toml"),
            None => base.join("Cargo.toml"),
        };
        fs::read_to_string(path).ok()
    };
    let missing = mirror::missing_mirror_names(primary_repo, siblings, &seeds, &mut read_manifest)
        .map_err(|error| match error {
            mirror::ClosureWalkError::AbsentManifest { anchor } => anyhow!(
                "{anchor}/Cargo.toml is not in the staged trees — cargo would fail to read it at build time, so the job refuses here (issue 160)"
            ),
            mirror::ClosureWalkError::TooManyManifests { cap } => anyhow!(
                "the mirror closure walk passed its {cap}-manifest cap — refusing to scan blind (issue 160)"
            ),
        })?;
    if missing.is_empty() {
        return Ok(());
    }
    let list = missing
        .iter()
        .map(|dep| format!("{} (named by {}'s manifest)", dep.name, dep.named_by))
        .collect::<Vec<_>>()
        .join(", ");
    match root {
        Some(_) => bail!(
            "missing mirrors: {list} — every manifest the mirror stages (roots, members and path-dep targets) must resolve inside it; add each name as repo@<sha> to ONE comma-separated --mirror flag (issue 160; one refusal names the whole closure)"
        ),
        None => bail!(
            "undeclared siblings: {list} — a member manifest reaches past this worktree to a LIVE checkout, unpinned (the sprint!326 T2 laundering class); declare each name with --mirror name@<sha> (ONE comma-separated flag) so the runner stages it at that sha (issue 160)"
        ),
    }
}

impl Mailroom {
    // agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
    #[allow(clippy::disallowed_methods)]
    pub(super) fn prepare_worktree(
        &self,
        spec: &JobSpec,
    ) -> Result<(Option<PathBuf>, Option<Checkout>)> {
        let Some(target) = &spec.worktree else {
            return Ok((spec.cwd.clone().map(PathBuf::from), None));
        };
        let (repo, _sha) = target
            .split_once('@')
            .context("--worktree needs repo@sha")?;
        validate_name(repo)?;
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .context("no home directory")?;
        // Issue 151: the runner's own rig record names its clone root, so a
        // rig whose clones live elsewhere (`E:/git` on the 4090) needs no
        // filesystem aliases. `$HOME/git` stays last as the fallback.
        let mut roots = Vec::new();
        if let Ok(rigs) = self.rigs()
            && let Some(rig) = rigs.rigs.get(&rigs.self_rig)
            && let Some(git_root) = &rig.git_root
        {
            roots.push(PathBuf::from(git_root));
        }
        roots.push(PathBuf::from(&home).join("git"));
        self.prepare_worktree_under(spec, &roots)
    }

    // The roots parameter exists for tests: real lookup reads $HOME, and
    // process-global env mutation under a parallel harness is not allowed.
    // agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
    #[allow(clippy::disallowed_methods)]
    fn prepare_worktree_under(
        &self,
        spec: &JobSpec,
        roots: &[PathBuf],
    ) -> Result<(Option<PathBuf>, Option<Checkout>)> {
        let worktree = spec
            .worktree
            .as_deref()
            .context("--worktree needs repo@sha")?;
        let primary = mirror::Target::parse(worktree).context("--worktree needs repo@sha")?;
        let repo = primary.repo.as_str();
        // The sibling cap is a submit-side gate (`--allow-big-mirror` is not on
        // the wire); everything structural is re-checked here, because a spec
        // can arrive from any build.
        let siblings = match &spec.mirror {
            Some(mirror) => {
                mirror::validate(Some(worktree), mirror, true).context("preparing the worktree")?
            }
            None => Vec::new(),
        };
        let find_repo = |name: &str| {
            roots
                .iter()
                .map(|root| root.join(name))
                .find(|path| path.join(".git").exists())
                .with_context(|| format!("repo {name} not found under the git roots"))
        };
        let repo_path = find_repo(repo)?;
        // UUIDv7 prefixes repeat across a batch. Keep the entire identifier
        // and validate it before using it as part of a path component.
        let id = &spec.id;
        anyhow::ensure!(
            !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "invalid worktree job id"
        );
        // Issue 087: fleet repos resolve siblings by relative path
        // (`../seal-std`, `../../riir-shader`), which resolve against the
        // worktree's location — under the temp dir there are no siblings.
        // Beside the source repo, `../<sibling>` reaches the real checkouts.
        //
        // Issue 095: a MIRROR changes that layout instead of adding to it.
        // Primary and siblings all go under one per-job root as `<root>/<repo>`,
        // so `../lib` from the primary lands on the mirrored `lib` — and a dep
        // that climbs further (`../../live`) is caught below, never resolved.
        let repo_parent = repo_path.parent().context("repo parent")?;
        let root = match siblings.is_empty() {
            true => None,
            false => Some(repo_parent.join(format!(".agent-mail-mirror-{id}"))),
        };
        let worktree_path = |name: &str| match &root {
            Some(root) => root.join(name),
            None => repo_parent.join(format!("{name}-job-{id}")),
        };
        let primary_path = worktree_path(repo);
        anyhow::ensure!(
            !primary_path.exists(),
            "worktree path {} already exists; remove it (or a crashed job's debris) and retry",
            primary_path.display()
        );
        // A mirror's worktrees are all inside its root, so one check on the
        // root is what keeps a crashed job's mirror from being built into.
        if let Some(root) = &root {
            anyhow::ensure!(
                !root.exists(),
                "mirror root {} already exists; remove it (or a crashed job's debris) and retry",
                root.display()
            );
        }

        // Primary first, then each sibling in declared order. Every worktree
        // that lands is recorded, so whatever fails later takes them all back.
        let mut added: Vec<Worktree> = Vec::new();
        let mut mirrored: Vec<(mirror::Target, Worktree)> = Vec::new();
        // Issue 160: every staged tree the closure walk may read, primary
        // first, then the siblings in declared order.
        let mut staged: Vec<(String, PathBuf)> = vec![(repo.to_string(), primary_path.clone())];
        let built = add_worktree(&repo_path, &primary_path, &primary.sha)
            .map(|_| {
                added.push(Worktree {
                    repo: repo_path.clone(),
                    path: primary_path.clone(),
                })
            })
            .and_then(|_| {
                siblings.iter().try_for_each(|target| {
                    let sibling_repo = find_repo(&target.repo)?;
                    let path = worktree_path(&target.repo);
                    add_worktree(&sibling_repo, &path, &target.sha)?;
                    staged.push((target.repo.clone(), path.clone()));
                    added.push(Worktree {
                        repo: sibling_repo.clone(),
                        path: path.clone(),
                    });
                    mirrored.push((
                        target.clone(),
                        Worktree {
                            repo: sibling_repo,
                            path,
                        },
                    ));
                    Ok(())
                })
            });
        // The isolation guarantee (condition 2), asked only once the whole
        // mirror exists: nothing the primary's manifest names may point out
        // of it. A plain worktree has no mirror to stay inside. The
        // transitive closure walk (issue 160) runs right after: every
        // staged manifest — roots, members, path-dep targets — must resolve
        // inside what the job pinned too, and one refusal names the whole
        // missing list before the preflight or command can run.
        let outcome = built
            .and_then(|_| ensure_isolated(root.as_deref(), &primary_path, repo, &siblings))
            .and_then(|_| {
                ensure_mirror_closure(root.as_deref(), &primary_path, repo, &siblings, &staged)
            })
            .map(|_| Checkout {
                repo: repo_path,
                path: primary_path.clone(),
                siblings: mirrored,
                root: root.clone(),
            });
        let checkout = match outcome {
            Ok(checkout) => checkout,
            Err(error) => {
                // Rollback (condition 5): whatever landed goes away, root last.
                remove_worktrees(added.drain(..));
                if let Some(root) = &root {
                    fs::remove_dir_all(root).ok();
                }
                return Err(error);
            }
        };
        // A mirror's cwd is its ROOT — `cd <repo>` works from there; a plain
        // worktree's cwd is the worktree itself (issue 093).
        let cwd_base = root.unwrap_or_else(|| primary_path.clone());
        let cwd = match &spec.cwd {
            Some(sub) => cwd_base.join(sub),
            None => cwd_base,
        };
        Ok((Some(cwd), Some(checkout)))
    }

    // agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
    #[allow(clippy::disallowed_methods)]
    pub(super) fn cleanup_worktree(&self, worktree: Option<&Checkout>) {
        let Some(checkout) = worktree else {
            return;
        };
        remove_worktrees(checkout.worktrees());
        // The mirror root goes last: it is the cwd, and holds every `.target`.
        if let Some(root) = &checkout.root {
            fs::remove_dir_all(root).ok();
        }
    }

    /// A worktree job may only run where `~/git/<repo>` resolves each of its
    /// revisions. Asked ON the target — over SSH, or locally when the target
    /// is this rig — in ONE bounded probe for the whole list (primary first,
    /// then every `--mirror` sibling), so a refusal names the entry that
    /// failed. Every name and revision is validated before it is interpolated
    /// and quoted after (issue 095: the probe used to interpolate unquoted and
    /// never check the sha at all).
    pub fn ensure_worktree_resolvable(
        &self,
        target: &str,
        worktree: &str,
        mirror: Option<&str>,
    ) -> Result<()> {
        self.probe_resolvable_with(target, worktree, mirror, mirror::REMOTE_GIT_ROOT)
    }

    /// [`Self::ensure_worktree_resolvable`] against a chosen git root: the
    /// root is a shell expression evaluated where the probe runs, which lets
    /// tests point the local lane at a fixture instead of `$HOME/git`.
    fn probe_resolvable_with(
        &self,
        target: &str,
        worktree: &str,
        mirror: Option<&str>,
        git_root: &str,
    ) -> Result<()> {
        let targets = mirror::resolve_targets(worktree, mirror)?;
        let rigs = self.rigs()?;
        let rig = rigs.rigs.get(target).context("unknown target rig")?;
        // Issue 151: ask where THIS rig's clones are. A configured git_root
        // replaces the `$HOME/git` default the macs happen to satisfy; the
        // parameter stays as the fallback so tests can pin a fixture root.
        let git_root = rig.git_root.as_deref().unwrap_or(git_root);
        // The probe string must match the shell that parses it WHERE IT RUNS
        // (issue 1278): locally that is this platform; remotely it is read
        // from the target's live status probe, and anything unknown reads
        // POSIX — the historical form, never a refusal.
        let lines = if target == rigs.self_rig {
            let command = if cfg!(windows) {
                mirror::probe_command_windows(&targets, git_root)?
            } else {
                mirror::probe_command(&targets, git_root)?
            };
            // agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
            #[allow(clippy::disallowed_methods)]
            let output = shell_probe(&command).output()?;
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::to_string)
                .collect()
        } else {
            let os = self.remote_rig_os(rig).unwrap_or_default();
            let shell = mirror::ProbeShell::for_rig_os(&os);
            let command = mirror::probe_command_for(shell, &targets, git_root)?;
            let mut lines = Err(anyhow!("rig {target} has no ssh route"));
            for route in &rig.ssh {
                lines = self.ssh_within(
                    route,
                    &command,
                    mirror::PROBE_END,
                    resolve_timeout(targets.len()),
                );
                if lines.is_ok() {
                    break;
                }
            }
            lines.context(format!("cannot verify the worktree on rig {target}"))?
        };
        mirror::probe_verdict(&lines, &targets, target)
    }

    /// The target rig's reported OS, from its live status probe — the same
    /// `<bin> rig probe` round-trip `rig::probe_remote` runs (a plain argv
    /// command the Windows login shell parses fine, unlike the probe
    /// strings). `None` when every route fails or an old binary prints no
    /// JSON; the caller then reads the POSIX form.
    fn remote_rig_os(&self, rig: &crate::Rig) -> Option<String> {
        let command = format!("{} rig probe", rig.bin.as_deref().unwrap_or("agent-mail"));
        for route in &rig.ssh {
            let Ok(lines) = self.ssh_lines(route, &command, crate::rig::PROBE_END) else {
                continue;
            };
            let Some(json) = lines
                .iter()
                .rev()
                .find(|line| line.trim_start().starts_with('{'))
            else {
                continue;
            };
            if let Ok(probe) = serde_json::from_str::<crate::rig::RigProbe>(json) {
                return Some(probe.os);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::tests::{git, job, rehome_room};

    // ── Issue 087: the job worktree lives beside its repo ───────

    fn worktree_repo_fixture(root: &std::path::Path) -> (String, std::path::PathBuf) {
        let app = root.join("app");
        let lib = root.join("lib");
        fs::create_dir_all(app.join(".git")).unwrap();
        fs::create_dir_all(&lib).unwrap();
        git(&app, &["init", "--quiet"]);
        fs::write(app.join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
        git(&app, &["add", "."]);
        git(&app, &["commit", "--quiet", "-m", "init"]);
        let sha = git(&app, &["rev-parse", "HEAD"]);
        (sha, lib)
    }

    #[test]
    fn a_job_worktree_lands_beside_its_repo_so_sibling_path_deps_resolve() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        fs::create_dir_all(&git_root).unwrap();
        let (sha, lib) = worktree_repo_fixture(&git_root);
        let mut spec = job("01wtr000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{sha}"));

        let (cwd, worktree) = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .unwrap();
        let worktree = worktree.expect("worktree prepared");
        assert_eq!(worktree.path.parent().unwrap(), git_root);
        assert_eq!(
            worktree.path.file_name().unwrap().to_string_lossy(),
            format!("app-job-{}", spec.id)
        );
        // The sibling-safe property: `../lib` FROM the worktree resolves to
        // the real checkout — the two-repo shape the %TEMP% placement broke.
        assert_eq!(
            std::fs::canonicalize(worktree.path.join("../lib")).unwrap(),
            std::fs::canonicalize(&lib).unwrap()
        );
        assert_eq!(cwd.as_deref(), Some(worktree.path.as_path()));
        // The dot-safety of the target dir: appended, not extension-rewritten.
        assert_eq!(
            worktree.target_dir(),
            git_root.join(format!("app-job-{}.target", spec.id))
        );
        // Cleanup contract: the worktree and its target dir are gone.
        room.cleanup_worktree(Some(&worktree));
        assert!(!worktree.path.exists());
        assert!(!worktree.target_dir().exists());
    }

    #[test]
    fn a_worktree_path_clash_refuses_instead_of_clobbering() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        fs::create_dir_all(&git_root).unwrap();
        let (sha, _lib) = worktree_repo_fixture(&git_root);
        let mut spec = job("01clh000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{sha}"));
        // Debris from a crashed run occupies the spot this job would take.
        fs::create_dir_all(git_root.join(format!("app-job-{}", spec.id))).unwrap();
        let error = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .expect_err("a clash must refuse");
        assert!(
            error.to_string().contains("already exists"),
            "unexpected error: {error:#}"
        );
    }

    #[test]
    fn worktree_target_dir_survives_dotted_repo_names() {
        let worktree = Worktree {
            repo: PathBuf::from("/roots/weird.dot").join("app.pkg"),
            path: PathBuf::from("/roots/weird.dot").join("app.pkg-job-01ab"),
        };
        assert_eq!(
            worktree.target_dir(),
            PathBuf::from("/roots/weird.dot").join("app.pkg-job-01ab.target")
        );
    }

    // ── Issue 095: `--mirror` pins the siblings under one per-job root ──

    /// One committed file in a fresh repo at `path`, returning its sha.
    fn committed_repo(path: &std::path::Path, manifest: &str) -> String {
        fs::create_dir_all(path.join(".git")).unwrap();
        git(path, &["init", "--quiet"]);
        fs::write(path.join("Cargo.toml"), manifest).unwrap();
        git(path, &["add", "."]);
        git(path, &["commit", "--quiet", "-m", "init"]);
        git(path, &["rev-parse", "HEAD"])
    }

    /// `committed_repo` with workspace member manifests: `members` is a
    /// list of (directory relative to the repo root, manifest text).
    fn committed_repo_with_members(
        path: &std::path::Path,
        manifest: &str,
        members: &[(&str, &str)],
    ) -> String {
        fs::create_dir_all(path.join(".git")).unwrap();
        git(path, &["init", "--quiet"]);
        fs::write(path.join("Cargo.toml"), manifest).unwrap();
        for (rel, member_manifest) in members {
            let file = path.join(rel).join("Cargo.toml");
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, member_manifest).unwrap();
        }
        git(path, &["add", "."]);
        git(path, &["commit", "--quiet", "-m", "init"]);
        git(path, &["rev-parse", "HEAD"])
    }

    struct MirrorFixture {
        app_sha: String,
        lib_sha: String,
        render_sha: String,
        /// The LIVE `lib` checkout — what a non-mirror build would resolve to.
        live_lib: PathBuf,
    }

    /// `gitroot/{app,lib,render}`, each a real repo. `app` path-deps
    /// `../lib`; `extra_deps` adds further `path = "…"` lines to its manifest.
    fn mirror_repo_fixture(root: &std::path::Path, extra_deps: &str) -> MirrorFixture {
        let app_manifest = format!(
            "[package]\nname = \"app\"\n\n[dependencies]\nlib = {{ path = \"../lib\" }}\n{extra_deps}"
        );
        MirrorFixture {
            app_sha: committed_repo(&root.join("app"), &app_manifest),
            lib_sha: committed_repo(&root.join("lib"), "[package]\nname = \"lib\"\n"),
            render_sha: committed_repo(&root.join("render"), "[package]\nname = \"render\"\n"),
            live_lib: root.join("lib"),
        }
    }

    /// The worktrees git still registers for `repo` (main checkout included).
    fn registered_worktrees(repo: &std::path::Path) -> Vec<String> {
        git(repo, &["worktree", "list", "--porcelain"])
            .lines()
            .filter(|line| line.starts_with("worktree "))
            .map(|line| line["worktree ".len()..].to_string())
            .collect()
    }

    #[test]
    fn a_mirrored_job_puts_primary_and_siblings_under_one_per_job_root() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        let fixture = mirror_repo_fixture(&git_root, "");
        let mut spec = job("01mir000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{}", fixture.app_sha));
        spec.mirror = Some(format!("lib@{}", fixture.lib_sha));
        let id = &spec.id;
        let root = git_root.join(format!(".agent-mail-mirror-{id}"));

        let (cwd, checkout) = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .unwrap();
        let checkout = checkout.expect("checkout prepared");
        // The layout: ONE per-job root beside the source repo, `<root>/<repo>`
        // for the primary AND the sibling. Never mixed with the 087 shape.
        assert_eq!(checkout.root.as_deref(), Some(root.as_path()));
        assert_eq!(checkout.path, root.join("app"));
        assert_eq!(checkout.repo, git_root.join("app"));
        assert_eq!(checkout.siblings.len(), 1);
        let (declared, sibling) = &checkout.siblings[0];
        assert_eq!(declared.to_string(), format!("lib@{}", fixture.lib_sha));
        assert_eq!(sibling.path, root.join("lib"));
        assert_eq!(sibling.repo, git_root.join("lib"));
        assert!(
            !git_root.join(format!("app-job-{}", spec.id)).exists(),
            "no beside-repo worktree"
        );
        // The isolation property: `../lib` FROM the primary resolves to the
        // MIRRORED lib, not the live checkout an 087 worktree would reach.
        assert_eq!(
            std::fs::canonicalize(checkout.path.join("../lib")).unwrap(),
            std::fs::canonicalize(&root.join("lib")).unwrap()
        );
        assert_ne!(
            std::fs::canonicalize(checkout.path.join("../lib")).unwrap(),
            std::fs::canonicalize(&fixture.live_lib).unwrap()
        );
        // The mirror shape: cwd is the ROOT, so `cd app` resolves from it.
        assert_eq!(cwd.as_deref(), Some(root.as_path()));
        assert!(root.join("app").is_dir() && root.join("lib").is_dir());
        // Each worktree has its own `.target`, dot-safe, all inside the root.
        assert_eq!(checkout.target_dir(), root.join("app.target"));
        assert_eq!(sibling.target_dir(), root.join("lib.target"));
        assert_eq!(
            checkout.target_dirs(),
            vec![
                ("app".into(), root.join("app.target")),
                ("lib".into(), root.join("lib.target"))
            ]
        );
        // Both repos registered exactly one extra worktree each.
        assert_eq!(registered_worktrees(&checkout.repo).len(), 2);
        assert_eq!(registered_worktrees(&sibling.repo).len(), 2);

        // Teardown: primary + sibling + the root, and the registries are clean.
        let primary_repo = checkout.repo.clone();
        let sibling_repo = sibling.repo.clone();
        room.cleanup_worktree(Some(&checkout));
        assert!(!root.exists(), "the per-job root is gone, targets with it");
        assert_eq!(registered_worktrees(&primary_repo).len(), 1);
        assert_eq!(registered_worktrees(&sibling_repo).len(), 1);
        // The live checkouts were never touched.
        assert!(fixture.live_lib.join(".git").is_dir());
    }

    #[test]
    fn a_mirror_joins_cwd_under_the_root_like_the_gate_scripts_expect() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        let fixture = mirror_repo_fixture(&git_root, "");
        let mut spec = job("01cwd000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{}", fixture.app_sha));
        spec.mirror = Some(format!("lib@{}", fixture.lib_sha));
        spec.cwd = Some("app/crates".into());
        let (cwd, checkout) = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .unwrap();
        let checkout = checkout.expect("checkout prepared");
        // `--cwd DIR` joins under the ROOT (the mirrored shape), and the
        // primary's manifest is still what the isolation check reads.
        assert_eq!(
            cwd,
            checkout.root.as_ref().map(|root| root.join("app/crates"))
        );
        room.cleanup_worktree(Some(&checkout));
    }

    #[test]
    fn an_undeclared_path_dep_fails_the_mirror_and_rolls_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        // A SECOND path dep (`../render`) that --mirror does not declare.
        let fixture = mirror_repo_fixture(
            &git_root,
            "[dependencies]\nrender = { path = \"../render\" }\n",
        );
        let mut spec = job("01und000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{}", fixture.app_sha));
        spec.mirror = Some(format!("lib@{}", fixture.lib_sha));
        let id = &spec.id;
        let root = git_root.join(format!(".agent-mail-mirror-{id}"));

        let error = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .expect_err("an undeclared sibling must fail hard");
        let message = format!("{error:#}");
        assert!(
            message.contains("undeclared sibling \"render\""),
            "the failure must name it: {message}"
        );
        assert!(message.contains("--mirror"), "{message}");
        // Nothing survives the refusal — no root, no registered worktrees.
        assert!(!root.exists(), "rolled back");
        assert_eq!(registered_worktrees(&git_root.join("app")).len(), 1);
        assert_eq!(registered_worktrees(&git_root.join("lib")).len(), 1);
        assert!(git_root.join("render").is_dir(), "the live checkout stays");

        // The same job with `render` declared passes: the gate is the list.
        spec.mirror = Some(format!(
            "lib@{},render@{}",
            fixture.lib_sha, fixture.render_sha
        ));
        let (_cwd, checkout) = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .unwrap();
        room.cleanup_worktree(checkout.as_ref());
        assert!(!root.exists());
    }

    #[test]
    fn a_path_dep_that_climbs_past_the_mirror_fails_even_when_declared() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        // `../../lib` from `<root>/app` leaves the root for the LIVE lib.
        let fixture = mirror_repo_fixture(
            &git_root,
            "[dependencies]\nlive = { path = \"../../lib\" }\n",
        );
        let mut spec = job("01esc000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{}", fixture.app_sha));
        spec.mirror = Some(format!("lib@{}", fixture.lib_sha));
        let error = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .expect_err("an escape to a live checkout must fail");
        assert!(
            format!("{error:#}").contains("undeclared sibling \"lib\""),
            "{error:#}"
        );
        assert!(
            !git_root
                .join(format!(".agent-mail-mirror-{}", spec.id))
                .exists(),
            "rolled back"
        );
    }

    #[test]
    fn a_failing_sibling_add_rolls_back_the_worktrees_already_added() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        let fixture = mirror_repo_fixture(&git_root, "");
        let mut spec = job("01rbk000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{}", fixture.app_sha));
        // `lib` resolves; `render` is a repo whose sha is not there, so the
        // SECOND sibling add fails after app and lib already landed.
        spec.mirror = Some(format!(
            "lib@{},render@{}",
            fixture.lib_sha, "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
        ));
        let id = &spec.id;
        let root = git_root.join(format!(".agent-mail-mirror-{id}"));

        let error = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .expect_err("a failing sibling add must fail the job");
        let message = format!("{error:#}");
        assert!(
            message.contains("git worktree add") && message.contains("render"),
            "names the sibling that failed: {message}"
        );
        // Rollback: app and lib are unregistered, the root is gone.
        assert!(!root.exists(), "the root and every worktree in it are gone");
        assert_eq!(registered_worktrees(&git_root.join("app")).len(), 1);
        assert_eq!(registered_worktrees(&git_root.join("lib")).len(), 1);
        assert_eq!(registered_worktrees(&git_root.join("render")).len(), 1);
        // The retry is not blocked by debris.
        spec.mirror = Some(format!("lib@{}", fixture.lib_sha));
        let (_cwd, checkout) = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .unwrap();
        room.cleanup_worktree(checkout.as_ref());
        assert!(!root.exists());
    }

    #[test]
    fn jobs_with_the_same_timestamp_can_overlap_in_both_layouts() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let roots = [dir.path().join("gitroot")];
        let fixture = mirror_repo_fixture(&roots[0], "");
        for mirror in [None, Some(format!("lib@{}", fixture.lib_sha))] {
            let prepare = |id| {
                let mut spec = job(id, Lane::Shared, 0.0);
                spec.worktree = Some(if mirror.is_some() {
                    format!("app@{}", fixture.app_sha)
                } else {
                    format!("lib@{}", fixture.lib_sha)
                });
                spec.mirror = mirror.clone();
                room.prepare_worktree_under(&spec, &roots)
                    .unwrap()
                    .1
                    .unwrap()
            };
            let a = prepare("01a2a156-5af8-7033-8643-512161ef17d9");
            let b = prepare("01a2a156-5af8-7033-8643-512161ef17da");
            assert_ne!(a.path, b.path);
            room.cleanup_worktree(Some(&a));
            assert!(b.path.join(".git").is_file());
            room.cleanup_worktree(Some(&b));
            assert_eq!(registered_worktrees(&roots[0].join("app")).len(), 1);
        }
    }

    #[test]
    fn a_mirror_root_clash_refuses_instead_of_building_into_debris() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        let fixture = mirror_repo_fixture(&git_root, "");
        let mut spec = job("01mcl000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{}", fixture.app_sha));
        spec.mirror = Some(format!("lib@{}", fixture.lib_sha));
        // Debris from a crashed run occupies the root this job would take.
        fs::create_dir_all(git_root.join(format!(".agent-mail-mirror-{}", spec.id))).unwrap();
        let error = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .expect_err("a clash must refuse");
        assert!(format!("{error:#}").contains("already exists"), "{error:#}");
        // Nothing was added to any repo.
        assert_eq!(registered_worktrees(&git_root.join("app")).len(), 1);
    }

    // ── sprint!326 T3: the wrong-tree sentinel ──

    #[test]
    fn the_sentinel_verifies_every_row_against_its_pinned_sha() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        let fixture = mirror_repo_fixture(&git_root, "");
        let mut spec = job("01sen000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{}", fixture.app_sha));
        spec.mirror = Some(format!("lib@{}", fixture.lib_sha));
        let (_cwd, checkout) = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .unwrap();
        let checkout = checkout.expect("checkout prepared");
        let primary = mirror::Target::parse(spec.worktree.as_deref().unwrap()).unwrap();
        let verified = checkout.verify(&primary).unwrap();
        assert_eq!(verified.len(), 2, "primary + sibling");
        assert_eq!(verified[0], format!("app @ {}", fixture.app_sha));
        assert_eq!(verified[1], format!("lib @ {}", fixture.lib_sha));
        room.cleanup_worktree(Some(&checkout));
    }

    #[test]
    fn the_sentinel_refuses_a_wrong_tree_naming_both_shas() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        let fixture = mirror_repo_fixture(&git_root, "");
        let mut spec = job("01wrg000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{}", fixture.app_sha));
        // The T2 gate refuses an undeclared `../lib` at prepare, so the row
        // is declared — what the sentinel then vouches is the STAGED tree.
        spec.mirror = Some(format!("lib@{}", fixture.lib_sha));
        let (_cwd, checkout) = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .unwrap();
        let checkout = checkout.expect("checkout prepared");
        // A second commit the fixture tree does NOT sit at: the object is
        // reachable (shared object db), so this is a genuine MISMATCH, not
        // a resolution failure.
        git(
            &git_root.join("app"),
            &["commit", "--quiet", "--allow-empty", "-m", "second"],
        );
        let other_sha = git(&git_root.join("app"), &["rev-parse", "HEAD"]);
        assert_ne!(other_sha, fixture.app_sha);
        let primary = mirror::Target::parse(&format!("app@{other_sha}")).unwrap();
        let error = checkout
            .verify(&primary)
            .expect_err("a wrong tree must refuse");
        let message = format!("{error:#}");
        assert!(message.contains("WRONG TREE"), "{message}");
        assert!(
            message.contains(&other_sha),
            "names the spec sha: {message}"
        );
        assert!(
            message.contains(&fixture.app_sha),
            "names the executed sha: {message}"
        );
        room.cleanup_worktree(Some(&checkout));
    }

    #[test]
    fn the_sentinel_fails_closed_when_the_tree_cannot_prove_itself() {
        let dir = tempfile::tempdir().unwrap();
        // Not a git repo at all: HEAD is unprovable — refuse, never pass.
        let bare = dir.path().join("not-a-repo");
        fs::create_dir_all(&bare).unwrap();
        let error = verify_pinned(&bare, "app@abc", "abc").expect_err("fail closed");
        assert!(
            format!("{error:#}").contains("cannot prove its HEAD"),
            "{error:#}"
        );
        // A pin absent from the tree's object db is equally a refusal.
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        let (sha, _lib) = worktree_repo_fixture(&git_root);
        let mut spec = job("01fcl000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{sha}"));
        let (_cwd, checkout) = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .unwrap();
        let checkout = checkout.expect("checkout prepared");
        let primary =
            mirror::Target::parse("app@deadbeefdeadbeefdeadbeefdeadbeefdeadbeef").unwrap();
        let error = checkout
            .verify(&primary)
            .expect_err("an unresolvable pin must refuse");
        assert!(
            format!("{error:#}").contains("does not resolve"),
            "{error:#}"
        );
        room.cleanup_worktree(Some(&checkout));
    }

    // ── sprint!326 T2: a plain worktree never builds against the live sibling ──

    #[test]
    fn a_plain_worktree_refuses_a_path_dep_that_would_hit_the_live_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        let fixture = mirror_repo_fixture(&git_root, "");
        let mut spec = job("01pwt000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{}", fixture.app_sha));
        // NO mirror: `../lib` from the beside-repo worktree would resolve to
        // the LIVE lib — the laundering door (the re-hit class died ENOENT
        // on the old layout; the 087 layout silently built against the
        // live tree). It must refuse, naming the row and the fix.
        let error = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .expect_err("an undeclared sibling must fail a plain worktree too");
        let message = format!("{error:#}");
        assert!(message.contains("undeclared sibling \"lib\""), "{message}");
        assert!(message.contains("LIVE lib"), "{message}");
        assert!(message.contains("--mirror lib@"), "{message}");
        // The worktree rolled back; the live checkout untouched.
        assert_eq!(registered_worktrees(&git_root.join("app")).len(), 1);
        assert!(fixture.live_lib.join(".git").is_dir());
        // Declaring the row stages it — the same spec with the row passes.
        spec.mirror = Some(format!("lib@{}", fixture.lib_sha));
        let (_cwd, checkout) = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .unwrap();
        let checkout = checkout.expect("declared rows are staged");
        assert_eq!(checkout.siblings.len(), 1);
        room.cleanup_worktree(Some(&checkout));
    }

    #[test]
    fn a_plain_worktree_with_only_internal_path_deps_passes() {
        // The 087 shape survives for single-repo builds: workspace-internal
        // paths (`crates/x`, `../app/...`) are not escapes.
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        let app = git_root.join("solo");
        let sha = committed_repo_with_members(
            &app,
            "[package]\nname = \"solo\"\n\n[dependencies]\ninner = { path = \"crates/inner\" }\n",
            &[("crates/inner", "[package]\nname = \"inner\"\n")],
        );
        let mut spec = job("01int000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("solo@{sha}"));
        let (_cwd, checkout) = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .unwrap();
        let checkout = checkout.expect("internal deps pass");
        assert!(checkout.siblings.is_empty());
        room.cleanup_worktree(Some(&checkout));
    }

    #[test]
    fn a_multi_row_mirror_materializes_every_row_as_a_sibling_checkout() {
        // sprint!326 T1: the probes 01a211d8-* / 627a0e9d verdict — a multi-
        // row sibling spec must compose ALL rows, not re-select one. Four
        // siblings, each verified at its own row sha by the T3 sentinel.
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        let app_sha = committed_repo(&git_root.join("app"), "[package]\nname = \"app\"\n");
        let rows: Vec<(String, String)> = ["a", "b", "c", "d"]
            .iter()
            .map(|name| {
                (
                    name.to_string(),
                    committed_repo(
                        &git_root.join(name),
                        &format!("[package]\nname = \"{name}\"\n"),
                    ),
                )
            })
            .collect();
        let mut spec = job("01mul000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{app_sha}"));
        spec.mirror = Some(
            rows.iter()
                .map(|(name, sha)| format!("{name}@{sha}"))
                .collect::<Vec<_>>()
                .join(","),
        );
        let (cwd, checkout) = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .unwrap();
        let checkout = checkout.expect("checkout prepared");
        assert_eq!(checkout.siblings.len(), 4, "every declared row staged");
        for (index, (name, sha)) in rows.iter().enumerate() {
            let (declared, sibling) = &checkout.siblings[index];
            assert_eq!(declared.repo, *name);
            assert_eq!(declared.sha, *sha);
            assert!(sibling.path.is_dir(), "{} landed", name);
        }
        // The sentinel vouches for the WHOLE checkout: primary + 4 rows.
        let primary = mirror::Target::parse(spec.worktree.as_deref().unwrap()).unwrap();
        let verified = checkout.verify(&primary).unwrap();
        assert_eq!(verified.len(), 5);
        // cwd is the root; every sibling is one hop from it.
        assert_eq!(cwd.as_deref(), checkout.root.as_deref());
        room.cleanup_worktree(Some(&checkout));
    }

    #[test]
    fn a_mirror_without_a_worktree_refuses_to_prepare() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        let fixture = mirror_repo_fixture(&git_root, "");
        // A hand-built spec that never passed `rig run`: the queue door and
        // the executor both refuse it.
        let mut spec = job("01now000000000000000000000000001", Lane::Shared, 0.0);
        spec.mirror = Some(format!("lib@{}", fixture.lib_sha));
        spec.worktree = None;
        let error = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .expect_err("--mirror needs --worktree");
        assert!(format!("{error:#}").contains("--worktree"), "{error:#}");
        assert!(
            room.enqueue_job(&spec).is_err(),
            "refused at the queue door too"
        );
        assert!(
            !room
                .jobs_dir("queue")
                .join(format!("{}.json", spec.id))
                .exists()
        );
    }

    // ── Issue 095: one bounded resolvability probe for the whole list ──

    #[test]
    fn the_probe_runs_the_whole_list_in_one_command_on_this_rig() {
        let (dir, room) = rehome_room();
        let git_root = dir.path().join("gitroot");
        let fixture = mirror_repo_fixture(&git_root, "");
        let worktree = format!("app@{}", fixture.app_sha);
        // Every target resolves: one local probe, no ssh route involved.
        room.probe_resolvable_with(
            "bmo",
            &worktree,
            Some(&format!("lib@{}", fixture.lib_sha)),
            &git_root.display().to_string(),
        )
        .unwrap();
        // The sha-validation fix: a revision the probe would have
        // interpolated unchecked now refuses before anything runs.
        let error = room
            .probe_resolvable_with(
                "bmo",
                &format!("app@{};id", fixture.app_sha),
                None,
                &git_root.display().to_string(),
            )
            .expect_err("a bad revision must refuse");
        assert!(
            format!("{error:#}").contains("invalid revision"),
            "{error:#}"
        );
        // An unresolvable sibling is named by the probe itself.
        let error = room
            .probe_resolvable_with(
                "bmo",
                &worktree,
                Some("lib@deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"),
                &git_root.display().to_string(),
            )
            .expect_err("a missing sha must refuse");
        assert!(
            format!("{error:#}")
                .contains("rig bmo cannot resolve lib@deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"),
            "{error:#}"
        );
        // A repo that is not on the rig at all.
        let error = room
            .probe_resolvable_with(
                "bmo",
                &worktree,
                Some("nope@abc"),
                &git_root.display().to_string(),
            )
            .expect_err("a missing repo must refuse");
        assert!(
            format!("{error:#}").contains("rig bmo cannot resolve nope@abc"),
            "{error:#}"
        );
    }

    #[test]
    fn the_probe_refuses_a_mirror_sibling_a_move_would_need() {
        // `move_job_local` re-validates resolvability on the target through
        // this probe before its atomic re-home. The move itself needs live
        // rig routes (`rig::status`), so what is pinned here is the refusal
        // the move surfaces: the whole list, naming the sibling that fails.
        let (dir, room) = rehome_room();
        let git_root = dir.path().join("gitroot");
        let fixture = mirror_repo_fixture(&git_root, "");
        let mut spec = job("01prb000000000000000000000000001", Lane::Shared, 0.0);
        spec.movable = true;
        spec.worktree = Some(format!("app@{}", fixture.app_sha));
        // `render` exists on this rig, but not at that sha.
        spec.mirror = Some(format!(
            "lib@{},render@deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
            fixture.lib_sha
        ));
        fs::create_dir_all(room.jobs_dir("queue")).unwrap();
        write_json(
            &room.jobs_dir("queue").join(format!("{}.json", spec.id)),
            &spec,
        )
        .unwrap();
        let error = room
            .probe_resolvable_with(
                "bmo",
                spec.worktree.as_deref().unwrap(),
                spec.mirror.as_deref(),
                &git_root.display().to_string(),
            )
            .expect_err("the move must refuse");
        assert!(
            format!("{error:#}").contains("cannot resolve render@deadbeef"),
            "{error:#}"
        );
        // The queue still holds the spec, untouched.
        assert!(
            room.jobs_dir("queue")
                .join(format!("{}.json", spec.id))
                .exists()
        );
    }

    // ── Issue 151: a rig's clones may live outside `$HOME/git` ───────

    #[test]
    fn a_rig_git_root_drives_the_probe_and_the_worktree_search() {
        let (dir, room) = rehome_room();
        let git_root = dir.path().join("elsewhere");
        let fixture = mirror_repo_fixture(&git_root, "");
        // Declare the rig's real clone root. The probe fallback stays the
        // historical `$HOME/git`, which holds no repos in this fixture —
        // everything below can only pass through the knob.
        let rigs_path = dir.path().join("rigs.json");
        fs::write(
            &rigs_path,
            format!(
                r#"{{"self":"bmo","orchestrator":"bmo","rigs":{{"bmo":{{"ssh":[],"git_root":"{}"}},"amo":{{"ssh":[]}}}}}}"#,
                git_root.display(),
            ),
        )
        .unwrap();

        // The probe resolves through the configured root.
        room.ensure_worktree_resolvable("bmo", &format!("app@{}", fixture.app_sha), None)
            .unwrap();

        // The runner searches the configured root first, so the mirror root
        // and the worktree land beside the repos that were found there.
        let mut spec = job("01gtr000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{}", fixture.app_sha));
        spec.mirror = Some(format!("lib@{}", fixture.lib_sha));
        let (_cwd, checkout) = room.prepare_worktree(&spec).unwrap();
        let checkout = checkout.expect("worktree prepared");
        let root = git_root.join(format!(".agent-mail-mirror-{}", spec.id));
        assert_eq!(checkout.root.as_deref(), Some(root.as_path()));
        assert_eq!(checkout.path, root.join("app"));
        assert_eq!(checkout.siblings.len(), 1);
        assert_eq!(checkout.siblings[0].1.path, root.join("lib"));
    }

    // ── issue 160: the transitive mirror-closure walk ──

    #[test]
    fn a_transitive_sibling_refuses_once_with_the_whole_closure() {
        // Attempt 3's shape: app declares lib; lib's own manifest path-deps
        // `../grand`. The one-level check passes; the closure walk refuses
        // naming grand — before the preflight or command can run.
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        let app_sha = committed_repo(
            &git_root.join("app"),
            "[dependencies]\nlib = { path = \"../lib\" }\n",
        );
        let lib_sha = committed_repo(
            &git_root.join("lib"),
            "[dependencies]\ngrand = { path = \"../grand\" }\n",
        );
        let grand_sha = committed_repo(&git_root.join("grand"), "");
        let mut spec = job("01trn000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{app_sha}"));
        spec.mirror = Some(format!("lib@{lib_sha}"));
        let id = &spec.id;
        let root = git_root.join(format!(".agent-mail-mirror-{id}"));

        let error = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .expect_err("a transitive sibling must fail the job");
        let message = format!("{error:#}");
        assert!(message.contains("missing mirrors"), "{message}");
        assert!(message.contains("grand"), "{message}");
        assert!(message.contains("named by lib's manifest"), "{message}");
        assert!(message.contains("--mirror"), "{message}");
        // Nothing survives the refusal — no root, no registered worktrees.
        assert!(!root.exists(), "rolled back");
        assert_eq!(registered_worktrees(&git_root.join("app")).len(), 1);
        assert_eq!(registered_worktrees(&git_root.join("lib")).len(), 1);
        assert!(git_root.join("grand").is_dir(), "the live checkout stays");

        // The whole closure declared passes.
        spec.mirror = Some(format!("lib@{lib_sha},grand@{grand_sha}"));
        let (_cwd, checkout) = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .unwrap();
        room.cleanup_worktree(checkout.as_ref());
        assert!(!root.exists());
    }

    #[test]
    fn a_member_manifest_reaching_out_refuses_where_cargo_would_die() {
        // Attempt 2's shape: the primary's ROOT manifest is clean; its
        // workspace member `crates/engine` path-deps `../../../ndb`.
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        let app_sha = committed_repo_with_members(
            &git_root.join("app"),
            "[package]\nname = \"app\"\n\n[workspace]\nmembers = [\"crates/engine\"]\n",
            &[(
                "crates/engine",
                "[dependencies]\nndb = { path = \"../../../ndb\" }\n",
            )],
        );
        let lib_sha = committed_repo(&git_root.join("lib"), "");
        let mut spec = job("01mem000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{app_sha}"));
        spec.mirror = Some(format!("lib@{lib_sha}"));
        let id = &spec.id;
        let root = git_root.join(format!(".agent-mail-mirror-{id}"));

        let error = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .expect_err("the member's dep must fail the job");
        let message = format!("{error:#}");
        assert!(message.contains("ndb"), "{message}");
        assert!(message.contains("app/crates/engine"), "{message}");
        assert!(!root.exists(), "rolled back");

        // An absent member manifest is cargo's `failed to read` class,
        // refused at setup instead of at build time.
        let ghost_sha = committed_repo_with_members(
            &git_root.join("ghost"),
            "[workspace]\nmembers = [\"crates/ghost\"]\n",
            &[],
        );
        spec.worktree = Some(format!("ghost@{ghost_sha}"));
        let error = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .expect_err("an absent member manifest must fail the job");
        let message = format!("{error:#}");
        assert!(
            message.contains("app/crates/ghost") || message.contains("ghost/crates/ghost"),
            "{message}"
        );
        assert!(message.contains("fail to read"), "{message}");

        // Declaring ndb (a real repo) lets the first job pass.
        let ndb_sha = committed_repo(&git_root.join("ndb"), "");
        spec.worktree = Some(format!("app@{app_sha}"));
        spec.mirror = Some(format!("lib@{lib_sha},ndb@{ndb_sha}"));
        let (_cwd, checkout) = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .unwrap();
        room.cleanup_worktree(checkout.as_ref());
        assert!(!root.exists());
    }

    #[test]
    fn a_plain_worktree_member_reaching_out_is_refused_too() {
        // No mirror: the member's sibling dep would resolve to the LIVE
        // checkout — the sprint!326 T2 laundering class, one level deeper.
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        let app_sha = committed_repo_with_members(
            &git_root.join("app"),
            "[workspace]\nmembers = [\"crates/engine\"]\n",
            &[(
                "crates/engine",
                "[dependencies]\nndb = { path = \"../../../ndb\" }\n",
            )],
        );
        let _ = committed_repo(&git_root.join("ndb"), "");
        let mut spec = job("01pln000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{app_sha}"));
        let error = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .expect_err("the member's live-sibling dep must fail the job");
        let message = format!("{error:#}");
        assert!(message.contains("undeclared siblings"), "{message}");
        assert!(message.contains("ndb"), "{message}");
        assert!(message.contains("--mirror name@<sha>"), "{message}");
        // The beside-repo worktree was rolled back.
        assert!(
            !git_root.join(format!("app-job-{}", spec.id)).exists(),
            "rolled back"
        );
    }

    #[test]
    fn a_star_dir_member_list_enumerates_the_directory_and_refuses_the_offender() {
        // `crates/*` members enumerate on disk: engine is clean, util
        // reaches out — the refusal names util's dep.
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        let app_sha = committed_repo_with_members(
            &git_root.join("app"),
            "[workspace]\nmembers = [\"crates/*\"]\n",
            &[
                ("crates/engine", ""),
                (
                    "crates/util",
                    "[dependencies]\nextra = { path = \"../../../extra\" }\n",
                ),
            ],
        );
        let lib_sha = committed_repo(&git_root.join("lib"), "");
        let mut spec = job("01str000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{app_sha}"));
        spec.mirror = Some(format!("lib@{lib_sha}"));
        let error = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .expect_err("the enumerated member's dep must fail the job");
        let message = format!("{error:#}");
        assert!(message.contains("extra"), "{message}");
        assert!(message.contains("app/crates/util"), "{message}");
    }

    #[test]
    fn an_excluded_member_is_not_walked_and_a_wide_glob_refuses() {
        // cargo does not load workspace excludes, so their deps stay
        // invisible to the mirror: the excluded member may reach out.
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        let app_sha = committed_repo_with_members(
            &git_root.join("app"),
            "[workspace]\nmembers = [\"crates/engine\"]\nexclude = [\"repro/old\"]\n",
            &[
                ("crates/engine", ""),
                (
                    "repro/old",
                    "[dependencies]\nextra = { path = \"../../extra\" }\n",
                ),
            ],
        );
        let lib_sha = committed_repo(&git_root.join("lib"), "");
        let mut spec = job("01exc000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{app_sha}"));
        spec.mirror = Some(format!("lib@{lib_sha}"));
        let (_cwd, checkout) = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .expect("the excluded member's deps are cargo-invisible");
        room.cleanup_worktree(checkout.as_ref());

        // A wide glob cannot be enumerated — the walk refuses rather than
        // scan blind.
        let wide_sha = committed_repo(
            &git_root.join("wide"),
            "[workspace]\nmembers = [\"crates/*/*\"]\n",
        );
        spec.worktree = Some(format!("wide@{wide_sha}"));
        let error = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .expect_err("a wide members glob must refuse");
        let message = format!("{error:#}");
        assert!(message.contains("crates/*/*"), "{message}");
        assert!(
            message.contains("cannot enumerate a wide glob"),
            "{message}"
        );
    }
}
