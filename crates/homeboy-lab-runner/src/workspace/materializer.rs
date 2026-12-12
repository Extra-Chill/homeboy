use homeboy_core::error::posix_quote_arg;

use super::util::{owner_capture_shell, owner_restore_shell, parent_remote_path};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum WorkspaceMaterializationOperation {
    EnsureParent,
    CleanupOnExit(Vec<String>),
    RecreateTempDir,
    ExtractTarStdinToTemp,
    WriteStdinToBundle,
    VerifyBundleDigest(String),
    RecordBundleInObjectCache {
        head: String,
        ref_limit: usize,
    },
    /// Clone the transfer. A thin transfer borrows its prerequisites from the
    /// object cache, then
    /// copy every object reachable from `HEAD` and `retain` into the workspace
    /// so it does not depend on the cache. Bundled refs that are not branches
    /// (a pinned base, an extra fetch ref) are not refs in the clone, so they
    /// are retained by commit for the copy.
    CloneBundleToTemp {
        borrow_cache: bool,
        retain: Vec<String>,
    },
    /// Copy the closure of a commit the object cache already records into a
    /// fresh repository, with no transfer.
    CloneObjectCacheToTemp {
        head: String,
    },
    SetGitOrigin(String),
    CheckoutGitRef {
        head: String,
        branch: Option<String>,
    },
    ResetAndCleanGit {
        head: String,
    },
    GuardCleanGitWorkspace {
        allow_dirty: bool,
    },
    VerifyGitBaseline {
        remote_url: String,
        head: String,
        changed_since_base: Option<String>,
    },
    SyncGitCheckout {
        remote_url: String,
        head: String,
        branch: Option<String>,
        changed_since_base: Option<String>,
        fetch_refs: Vec<String>,
        allow_dirty: bool,
    },
    AtomicReplaceTemp,
}

#[derive(Debug, Clone)]
pub(super) struct WorkspaceMaterializer {
    remote_path: String,
    bundle: Option<String>,
    capture_owner: bool,
    restore_owner: bool,
    operations: Vec<WorkspaceMaterializationOperation>,
    metadata_only: bool,
}

impl WorkspaceMaterializer {
    pub(super) fn new(remote_path: impl Into<String>) -> Self {
        Self {
            remote_path: remote_path.into(),
            bundle: None,
            capture_owner: false,
            restore_owner: false,
            operations: Vec::new(),
            metadata_only: false,
        }
    }

    /// Stage the transfer in `$bundle`, with `$cache` naming the runner's
    /// object cache for this source remote.
    pub(super) fn with_bundle_file(mut self, object_cache: &str) -> Self {
        self.bundle = Some(object_cache.to_string());
        self
    }

    pub(super) fn metadata_only(mut self, enabled: bool) -> Self {
        self.metadata_only = enabled;
        self
    }

    pub(super) fn capture_owner(mut self) -> Self {
        self.capture_owner = true;
        self
    }

    pub(super) fn restore_owner(mut self) -> Self {
        self.restore_owner = true;
        self
    }

    pub(super) fn op(mut self, operation: WorkspaceMaterializationOperation) -> Self {
        self.operations.push(operation);
        self
    }

    pub(super) fn command(&self) -> String {
        let parent = parent_remote_path(&self.remote_path);
        let mut prefix = format!(
            "parent={parent}; dest={dest}; tmp=\"${{dest}}.tmp.$$\"",
            parent = posix_quote_arg(parent.as_str()),
            dest = posix_quote_arg(&self.remote_path),
        );
        if let Some(object_cache) = &self.bundle {
            prefix.push_str("; bundle=\"${dest}.bundle.$$\"");
            // `git -C "$cache"` resolves a relative path inside the cache, so a
            // relative destination (the batch protocol installs into `./git`)
            // would never record its transfer and every later transfer would
            // ship the full closure (#20431).
            prefix.push_str("; case $bundle in /*) ;; *) bundle=\"$PWD/$bundle\" ;; esac");
            prefix.push_str(&format!("; cache={}", posix_quote_arg(object_cache)));
            // Bundles are controller-complete transfers. A runner must not
            // lazily recover a missing object from the source remote.
            prefix.push_str("; export GIT_NO_LAZY_FETCH=1");
        }
        if self.capture_owner {
            prefix.push_str("; ");
            prefix.push_str(&owner_capture_shell("$parent"));
        }

        let mut commands = Vec::new();
        for operation in &self.operations {
            if self.metadata_only {
                match operation {
                    WorkspaceMaterializationOperation::CheckoutGitRef { head, branch } => {
                        let target = branch.as_ref().map_or_else(
                            || format!("git -C \"$tmp\" update-ref --no-deref HEAD {}", posix_quote_arg(head)),
                            |branch| format!("git -C \"$tmp\" update-ref {reference} {head} && git -C \"$tmp\" symbolic-ref HEAD {reference}", reference = posix_quote_arg(&format!("refs/heads/{branch}")), head = posix_quote_arg(head)),
                        );
                        commands.push(target);
                        continue;
                    }
                    WorkspaceMaterializationOperation::ResetAndCleanGit { .. }
                    | WorkspaceMaterializationOperation::GuardCleanGitWorkspace { .. }
                    | WorkspaceMaterializationOperation::VerifyGitBaseline { .. } => continue,
                    _ => {}
                }
            }
            commands.push(operation.shell());
        }
        if self.restore_owner {
            commands.push(owner_restore_shell("$parent", "$dest"));
        }

        format!("{prefix}; {}", commands.join(" && "))
    }
}

impl WorkspaceMaterializationOperation {
    fn shell(&self) -> String {
        match self {
            Self::EnsureParent => "mkdir -p \"$parent\"".to_string(),
            Self::CleanupOnExit(paths) => format!(
                "trap 'rm -rf {}' EXIT",
                paths
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
            Self::RecreateTempDir => "rm -rf \"$tmp\" && mkdir -p \"$tmp\"".to_string(),
            // v3 snapshot provenance binds the owner execute capability. Tar's
            // default extraction applies the runner umask, which can erase that
            // bit before the verifier sees the materialized tree.
            Self::ExtractTarStdinToTemp => "tar -p -C \"$tmp\" -xf -".to_string(),
            Self::WriteStdinToBundle => {
                "rm -rf \"$tmp\" \"$bundle\" && cat > \"$bundle\"".to_string()
            }
            Self::VerifyBundleDigest(expected) => format!(
                "test \"$(shasum -a 256 \"$bundle\" | awk '{{print $1}}')\" = {expected}",
                expected = posix_quote_arg(expected)
            ),
            // Record the verified transfer for later thin bundles. The cache is an
            // optimization: failing to update it never fails materialization.
            // The outer group scopes `|| true` so it cannot rescue an earlier
            // failed step of the surrounding `&&` chain.
            // Each head gets its own ref, so concurrent installs never contend
            // for one ref lock; only the newest `ref_limit` refs are retained.
            Self::RecordBundleInObjectCache { head, ref_limit } => format!(
                "{{ {{ mkdir -p \"$(dirname \"$cache\")\" && {{ [ -d \"$cache\" ] || git init -q --bare \"$cache\"; }} && git -C \"$cache\" fetch -q --no-tags \"$bundle\" {refspec} && git -C \"$cache\" for-each-ref --sort=-committerdate --format='%(refname)' refs/homeboy/ | tail -n +{first_evicted} | while IFS= read -r ref; do git -C \"$cache\" update-ref -d \"$ref\"; done; }} >/dev/null 2>&1 || true; }}",
                refspec = posix_quote_arg(&format!("+HEAD:refs/homeboy/{head}")),
                first_evicted = ref_limit + 1,
            ),
            // Complete bundles never borrow from a possibly damaged cache.
            // Thin clones pin retained commits while copying their closure.
            Self::CloneBundleToTemp {
                borrow_cache: false,
                ..
            } => "git clone --no-checkout \"$bundle\" \"$tmp\"".to_string(),
            Self::CloneBundleToTemp { retain, .. } => {
                let pins = retain
                    .iter()
                    .enumerate()
                    .map(|(index, commit)| {
                        format!(
                            " && git -C \"$tmp\" update-ref refs/homeboy-retain/{index} {commit}",
                            commit = posix_quote_arg(commit)
                        )
                    })
                    .collect::<String>();
                format!(
                    "git clone --no-checkout --reference-if-able \"$cache\" \"$bundle\" \"$tmp\" && if [ -f \"$tmp/.git/objects/info/alternates\" ]; then true{pins} && git -C \"$tmp\" repack -a -d -q && rm -f \"$tmp/.git/objects/info/alternates\" && git -C \"$tmp\" rev-list --objects --all >/dev/null && {{ git -C \"$tmp\" for-each-ref --format='%(refname)' refs/homeboy-retain/ | while IFS= read -r ref; do git -C \"$tmp\" update-ref -d \"$ref\"; done; }}; fi"
                )
            }
            Self::CloneObjectCacheToTemp { head } => format!(
                "rm -rf \"$tmp\" && git init -q \"$tmp\" && git -C \"$tmp\" remote add origin \"$cache\" && git -C \"$tmp\" fetch -q --no-tags origin {refspec} && git -C \"$tmp\" rev-list --objects {head} >/dev/null",
                refspec = posix_quote_arg(&format!("refs/homeboy/{head}")),
                head = posix_quote_arg(head),
            ),
            Self::SetGitOrigin(remote_url) => format!(
                "git -C \"$tmp\" remote set-url origin {remote_url}",
                remote_url = posix_quote_arg(remote_url)
            ),
            Self::CheckoutGitRef { head, branch } => git_checkout_command(head, branch.as_deref()),
            Self::ResetAndCleanGit { head } => format!(
                "git -C \"$tmp\" reset --hard {head} && git -C \"$tmp\" clean -ffdqx",
                head = posix_quote_arg(head)
            ),
            Self::GuardCleanGitWorkspace { allow_dirty } => {
                dirty_git_workspace_guard("$dest", *allow_dirty)
            }
            Self::VerifyGitBaseline {
                remote_url,
                head,
                changed_since_base,
            } => verify_git_baseline_command(
                "$dest",
                remote_url,
                head,
                changed_since_base.as_deref(),
            ),
            Self::SyncGitCheckout {
                remote_url,
                head,
                branch,
                changed_since_base,
                fetch_refs,
                allow_dirty,
            } => sync_git_checkout_command(
                remote_url,
                head,
                branch.as_deref(),
                changed_since_base.as_deref(),
                fetch_refs,
                *allow_dirty,
            ),
            Self::AtomicReplaceTemp => "rm -rf \"$dest\" && mv \"$tmp\" \"$dest\"".to_string(),
        }
    }
}

fn verify_git_baseline_command(
    dest: &str,
    remote_url: &str,
    head: &str,
    changed_since_base: Option<&str>,
) -> String {
    let status = format!(
        "git -C {dest} status --porcelain=v1 2>/dev/null || true",
        dest = dest,
    );
    let changed_since = changed_since_base.map_or_else(String::new, |base| {
        format!(
            " && git -C {dest} rev-parse --verify -q {base}^{{commit}} >/dev/null && test \"$(git -C {dest} merge-base {base} HEAD)\" = {base}",
            base = posix_quote_arg(base),
        )
    });
    format!(
        "test -d {dest}/.git && test \"$(git -C {dest} rev-parse HEAD)\" = {head} && test \"$(git -C {dest} config --get remote.origin.url)\" = {remote_url}{changed_since} && test -z \"$({status})\"",
        dest = dest,
        head = posix_quote_arg(head),
        remote_url = posix_quote_arg(remote_url),
        changed_since = changed_since,
        status = status,
    )
}

fn git_checkout_command(head: &str, branch: Option<&str>) -> String {
    if let Some(branch) = branch {
        format!(
            "git -C \"$tmp\" checkout -B {branch} {head}",
            branch = posix_quote_arg(branch),
            head = posix_quote_arg(head),
        )
    } else {
        format!(
            "git -C \"$tmp\" checkout --detach {head}",
            head = posix_quote_arg(head)
        )
    }
}

pub(super) fn dirty_git_workspace_guard(dest: &str, allow_dirty: bool) -> String {
    let status = format!(
        "git -C {dest} status --porcelain=v1 2>/dev/null || true",
        dest = dest,
    );
    // Grouped so the guard composes inside an `&&` chain: its internal `;`
    // would otherwise let an earlier failed step fall through to the install.
    if allow_dirty {
        format!(
            "{{ dirty=$({status}); if [ -n \"$dirty\" ]; then printf '%s\\n' 'Homeboy Lab warning: --allow-dirty-lab-workspace is overwriting uncommitted runner workspace changes.' >&2; printf '%s\\n' \"$dirty\" >&2; fi; }}",
            status = status,
        )
    } else {
        format!(
            "{{ dirty=$({status}); if [ -n \"$dirty\" ]; then printf '%s\\n' 'Homeboy Lab refused to overwrite a dirty runner workspace.' >&2; printf '%s\\n' \"$dirty\" >&2; printf '%s\\n' 'Commit, stash, clean, or remove the runner workspace before retrying. Pass --allow-dirty-lab-workspace only for noisy investigation that may discard runner-side changes.' >&2; exit 97; fi; }}",
            status = status,
        )
    }
}

fn sync_git_checkout_command(
    remote_url: &str,
    head: &str,
    branch: Option<&str>,
    changed_since_base: Option<&str>,
    fetch_refs: &[String],
    allow_dirty: bool,
) -> String {
    if changed_since_base.is_none() && fetch_refs.is_empty() {
        return fresh_exact_git_checkout_command(remote_url, head, branch, allow_dirty);
    }

    let fetch_changed_since = changed_since_base
        .map(|base| {
            format!(
                " && (git -C \"$dest\" rev-parse --verify -q {} >/dev/null || git -C \"$dest\" fetch origin {})",
                posix_quote_arg(&format!("{base}^{{commit}}")),
                posix_quote_arg(base)
            )
        })
        .unwrap_or_default();
    let fetch_extra_refs = fetch_refs
        .iter()
        .map(|git_ref| {
            format!(
                " && git -C \"$dest\" fetch origin {}",
                posix_quote_arg(git_ref)
            )
        })
        .collect::<String>();
    let dirty_guard = dirty_git_workspace_guard("$dest", allow_dirty);

    let checkout = branch.map_or_else(
        || {
            format!(
                "git -C \"$dest\" checkout --detach {head}",
                head = posix_quote_arg(head)
            )
        },
        |branch| {
            format!(
                "git -C \"$dest\" checkout -B {branch} {head}",
                branch = posix_quote_arg(branch),
                head = posix_quote_arg(head),
            )
        },
    );
    format!(
        "if [ -d \"$dest\"/.git ]; then {dirty_guard} && git -C \"$dest\" reset --hard && git -C \"$dest\" clean -ffdqx && git -C \"$dest\" fetch --prune origin '+refs/heads/*:refs/remotes/origin/*'; else rm -rf \"$dest\" && git clone {remote_url} \"$dest\" && git -C \"$dest\" fetch --prune origin '+refs/heads/*:refs/remotes/origin/*'; fi{fetch_extra_refs}{fetch_changed_since} && {checkout} && git -C \"$dest\" reset --hard {head} && git -C \"$dest\" clean -ffdqx",
        remote_url = posix_quote_arg(remote_url),
        head = posix_quote_arg(head),
        checkout = checkout,
    )
}

fn fresh_exact_git_checkout_command(
    remote_url: &str,
    head: &str,
    branch: Option<&str>,
    allow_dirty: bool,
) -> String {
    // Re-use branch: an existing `.git` at `$dest` is already a valid checkout,
    // so resetting/cleaning it in place is safe and cheap.
    let reuse_checkout = branch.map_or_else(
        || {
            format!(
                "git -C \"$dest\" checkout --detach {head}",
                head = posix_quote_arg(head)
            )
        },
        |branch| {
            format!(
                "git -C \"$dest\" checkout -B {branch} {head}",
                branch = posix_quote_arg(branch),
                head = posix_quote_arg(head),
            )
        },
    );
    // Fresh-clone branch: build the whole checkout in the staging path `$tmp`
    // and only atomically rename it into `$dest` once HEAD is valid. A cancelled
    // or timed-out fresh clone leaves at most a partial `$tmp`, never a partial
    // `$dest` that `workspace list` would advertise as reusable (#8886).
    let tmp_checkout = branch.map_or_else(
        || {
            format!(
                "git -C \"$tmp\" checkout --detach {head}",
                head = posix_quote_arg(head)
            )
        },
        |branch| {
            format!(
                "git -C \"$tmp\" checkout -B {branch} {head}",
                branch = posix_quote_arg(branch),
                head = posix_quote_arg(head),
            )
        },
    );
    let reuse = format!(
        "{dirty_guard} && git -C \"$dest\" reset --hard && git -C \"$dest\" clean -ffdqx && git -C \"$dest\" fetch --prune origin '+refs/heads/*:refs/remotes/origin/*' && {reuse_checkout} && git -C \"$dest\" reset --hard {head} && git -C \"$dest\" clean -ffdqx",
        dirty_guard = dirty_git_workspace_guard("$dest", allow_dirty),
        reuse_checkout = reuse_checkout,
        head = posix_quote_arg(head),
    );
    let fresh = format!(
        "rm -rf \"$tmp\" && git init \"$tmp\" && git -C \"$tmp\" remote add origin {remote_url} && git -C \"$tmp\" fetch --filter=blob:none origin {head} && {tmp_checkout} && git -C \"$tmp\" reset --hard {head} && git -C \"$tmp\" clean -ffdqx && git -C \"$tmp\" rev-parse --verify -q HEAD >/dev/null && rm -rf \"$dest\" && mv \"$tmp\" \"$dest\"",
        remote_url = posix_quote_arg(remote_url),
        head = posix_quote_arg(head),
        tmp_checkout = tmp_checkout,
    );
    format!("if [ -d \"$dest\"/.git ]; then {reuse}; else {fresh}; fi")
}
