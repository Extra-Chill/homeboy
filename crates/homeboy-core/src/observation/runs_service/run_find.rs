//! `runs find`: resolve a free-form handle to persisted runs.
//!
//! An operator or agent usually holds a PR URL, `owner/repo#N`, a commit SHA
//! prefix, a branch or worktree handle, or an id fragment, not a persisted run
//! id. This module answers "which runs is that?" from the observation store's
//! run records alone. It never walks artifact or workspace directories: every
//! fact it matches on is a field of an indexed run row (#20409).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::command_run_id_label;
use crate::observation::{ObservationStore, RunCursor, RunListFilter, RunRecord};
use crate::{Error, Result};

/// Matches returned when the caller does not pass `--limit`.
pub const RUN_FIND_DEFAULT_LIMIT: usize = 20;
/// Largest page a caller may request.
pub const RUN_FIND_MAX_LIMIT: usize = 200;
/// Newest run rows read before the search reports itself partial.
pub const RUN_FIND_SCAN_ROW_LIMIT: usize = 5_000;
const SCAN_PAGE_SIZE: i64 = crate::observation::MAX_RUN_PAGE_LIMIT;
const MIN_SHA_PREFIX: usize = 4;

/// One way the query was read. A query can have several readings (`6cb73` is
/// both a SHA prefix and an id fragment); a run matches when any reading does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunHandleKind {
    /// A task or PR URL, `owner/repo#N`, `repo#N`, or a bare number.
    TaskRef,
    /// A commit SHA prefix (base, head or published).
    ShaPrefix,
    /// A branch name or a `repo@branch-slug` worktree handle.
    Branch,
    /// A fragment of a run, agent-task, Cook, workflow or runner job id.
    IdFragment,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunFindReport {
    pub query: String,
    pub interpretations: Vec<RunHandleKind>,
    /// Newest first, at most the requested limit.
    pub runs: Vec<RunFindMatch>,
    pub matched_runs: usize,
    /// More runs matched than the limit returned.
    pub truncated: bool,
    pub search: RunFindSearch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunFindSearch {
    pub source: String,
    pub scanned_rows: usize,
    pub row_limit: usize,
    /// False only when the row limit stopped the scan before the store, or the
    /// requested page, was exhausted. A miss is then not proof of absence.
    pub complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunFindMatch {
    pub id: String,
    pub kind: String,
    pub status: String,
    pub repo: Option<String>,
    pub task_url: Option<String>,
    pub head_sha: Option<String>,
    pub placement: String,
    pub created_at: String,
    pub matched_by: Vec<RunHandleKind>,
    pub commands: RunFindCommands,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunFindCommands {
    pub show: String,
    pub artifacts: String,
}

impl RunFindReport {
    /// Rewrite a report a runner daemon answered from its own store so its
    /// placement and follow-up commands name that runner.
    pub fn for_runner(mut self, runner_id: &str) -> Self {
        self.search.source = format!("connected_runner:{runner_id}");
        for run in &mut self.runs {
            if run.placement == "local" {
                run.placement = format!("runner:{runner_id}");
            }
            run.commands = RunFindCommands {
                show: format!(
                    "homeboy runner exec {runner_id} -- homeboy runs show {}",
                    run.id
                ),
                artifacts: format!("homeboy runs artifacts {} --runner {runner_id}", run.id),
            };
        }
        self
    }
}

/// Resolve `query` against the newest persisted runs, newest first.
pub fn find_runs(store: &ObservationStore, query: &str, limit: usize) -> Result<RunFindReport> {
    let handle = RunHandle::parse(query)?;
    let limit = limit.clamp(1, RUN_FIND_MAX_LIMIT);
    let mut runs = Vec::new();
    let mut scanned_rows = 0;
    let mut cursor: Option<RunCursor> = None;
    let complete = loop {
        let remaining = RUN_FIND_SCAN_ROW_LIMIT.saturating_sub(scanned_rows);
        if remaining == 0 {
            break false;
        }
        let page = store.list_runs_page(RunListFilter {
            limit: Some((remaining as i64).min(SCAN_PAGE_SIZE)),
            after: cursor,
            ..RunListFilter::default()
        })?;
        scanned_rows += page.runs.len();
        for run in &page.runs {
            let matched_by = handle.matches(run);
            if !matched_by.is_empty() {
                runs.push(run_find_match(run, matched_by));
            }
        }
        // One match past the page proves truncation; stop reading there.
        if runs.len() > limit || !page.truncated {
            break true;
        }
        cursor = page.next_cursor;
    };
    let truncated = runs.len() > limit;
    runs.truncate(limit);
    Ok(RunFindReport {
        query: handle.query,
        interpretations: handle.matchers.iter().map(Matcher::kind).collect(),
        matched_runs: runs.len(),
        runs,
        truncated,
        search: RunFindSearch {
            source: "controller_store".to_string(),
            scanned_rows,
            row_limit: RUN_FIND_SCAN_ROW_LIMIT,
            complete,
        },
    })
}

struct RunHandle {
    query: String,
    matchers: Vec<Matcher>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Matcher {
    Task(TaskRef),
    TaskUrl(String),
    Sha(String),
    Branch(String),
    Id(String),
}

impl Matcher {
    fn kind(&self) -> RunHandleKind {
        match self {
            Self::Task(_) | Self::TaskUrl(_) => RunHandleKind::TaskRef,
            Self::Sha(_) => RunHandleKind::ShaPrefix,
            Self::Branch(_) => RunHandleKind::Branch,
            Self::Id(_) => RunHandleKind::IdFragment,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TaskRef {
    owner: Option<String>,
    repo: Option<String>,
    number: u64,
}

impl RunHandle {
    fn parse(raw: &str) -> Result<Self> {
        let query = raw.trim().to_string();
        if query.is_empty() {
            return Err(Error::validation_invalid_argument(
                "query",
                "runs find needs a PR URL, owner/repo#N, number, commit SHA prefix, branch, worktree handle, or id fragment",
                Some(raw.to_string()),
                None,
            ));
        }
        let mut matchers = Vec::new();
        if query.contains("://") {
            matchers.push(match parse_task_url(&query) {
                Some(task) => Matcher::Task(task),
                None => Matcher::TaskUrl(normalize_url(&query)),
            });
        } else if let Some(task) = parse_repo_ref(&query) {
            matchers.push(Matcher::Task(task));
        } else if let Ok(number) = query.parse::<u64>() {
            // A bare number names a PR or issue. Digits are also hex, but a
            // numeric SHA prefix is too ambiguous to read as one.
            matchers.push(Matcher::Task(TaskRef {
                owner: None,
                repo: None,
                number,
            }));
        } else {
            if query.len() >= MIN_SHA_PREFIX && query.chars().all(|ch| ch.is_ascii_hexdigit()) {
                matchers.push(Matcher::Sha(query.to_ascii_lowercase()));
            }
            matchers.push(Matcher::Branch(query.clone()));
            matchers.push(Matcher::Id(query.clone()));
        }
        Ok(Self { query, matchers })
    }

    fn matches(&self, run: &RunRecord) -> Vec<RunHandleKind> {
        let facts = RunFacts::of(run);
        let mut kinds = Vec::new();
        for matcher in &self.matchers {
            let kind = matcher.kind();
            if !kinds.contains(&kind) && facts.matches(matcher) {
                kinds.push(kind);
            }
        }
        kinds
    }
}

/// The indexed provenance of one run row that `runs find` matches on. Read
/// only from named fields: agent-task metadata can carry diagnostics and
/// redacted environment, so it is never flattened wholesale.
struct RunFacts {
    ids: Vec<String>,
    task_urls: Vec<String>,
    repos: Vec<String>,
    shas: Vec<String>,
    published_shas: Vec<String>,
    branches: Vec<String>,
    worktrees: Vec<String>,
}

const AGENT_TASK: &str = "/agent_task_run";
const AGENT_TASK_METADATA: &str = "/agent_task_run/metadata";

impl RunFacts {
    fn of(run: &RunRecord) -> Self {
        let meta = &run.metadata_json;
        let mut ids = vec![run.id.clone()];
        ids.extend(
            run.command
                .as_deref()
                .and_then(command_run_id_label)
                .map(str::to_string),
        );
        ids.extend(strings(
            meta,
            &[
                "/requested_run_id",
                "/parent_run_id",
                "/caller_run_id",
                "/mirror_run_id",
                "/persisted_run_id",
                "/run_id",
                "/workflow_id",
                "/workflow_instance_id",
                "/lab/run_label",
                "/lab/remote_job_id",
                "/lab/remote_job/id",
            ],
        ));
        ids.extend(prefixed(
            meta,
            AGENT_TASK,
            &[
                "/run_id",
                "/plan_id",
                "/lab_handoff/runner_job_id",
                "/runner_binding/job_id",
                "/remote_run_id",
                "/cook_membership/cook_id",
                "/metadata/workflow_id",
                "/metadata/workflow_instance_id",
            ],
        ));

        let mut task_urls = array_field(
            meta,
            "/agent_task_run/metadata/activity_contexts",
            "task_url",
        );
        task_urls.extend(prefixed(
            meta,
            AGENT_TASK_METADATA,
            &["/activity_context/task_url", "/task_url"],
        ));
        task_urls.extend(strings(meta, &["/task_url", "/pr_url"]));
        let publication = publication_pointers();
        task_urls.extend(strings_owned(
            meta,
            publication.iter().map(|p| format!("{p}/pr_url")),
        ));

        let mut repos = array_field(
            meta,
            "/agent_task_run/metadata/activity_contexts",
            "repository",
        );
        repos.extend(prefixed(
            meta,
            AGENT_TASK_METADATA,
            &["/activity_context/repository"],
        ));
        repos.extend(prefixed(
            meta,
            AGENT_TASK,
            &["/submission/repository/component_id"],
        ));
        repos.extend(run.component_id.clone());
        repos.extend(strings(meta, &["/repo", "/repository"]));

        let published_shas = strings_owned(
            meta,
            publication.iter().flat_map(|p| {
                [
                    format!("{p}/pushed_sha"),
                    format!("{p}/commit"),
                    format!("{p}/revision/publication_sha"),
                ]
            }),
        );
        let mut shas = prefixed(
            meta,
            AGENT_TASK,
            &["/candidate/candidate_sha", "/candidate/base_sha"],
        );
        shas.extend(run.git_sha.clone());
        shas.extend(strings(meta, &["/head_sha", "/base_sha"]));

        // Cook records its branch as the finalization head.
        let branches = prefixed(
            meta,
            AGENT_TASK_METADATA,
            &[
                "/cook_delivery/artifacts/finalization/head",
                "/cook_delivery/artifacts/finalization/publication_intent/target/head",
            ],
        );

        let mut worktrees = array_field(
            meta,
            "/agent_task_run/metadata/activity_contexts",
            "worktree",
        );
        worktrees.extend(prefixed(meta, AGENT_TASK, &["/workspace_identity/locator"]));
        worktrees.extend(run.cwd.clone());

        Self {
            ids,
            task_urls,
            repos,
            shas,
            published_shas,
            branches,
            worktrees,
        }
    }

    fn matches(&self, matcher: &Matcher) -> bool {
        match matcher {
            Matcher::Task(task) => self
                .task_urls
                .iter()
                .filter_map(|url| parse_task_url(url))
                .any(|candidate| task.matches(&candidate)),
            Matcher::TaskUrl(url) => self
                .task_urls
                .iter()
                .any(|candidate| normalize_url(candidate) == *url),
            Matcher::Sha(prefix) => self
                .published_shas
                .iter()
                .chain(&self.shas)
                .any(|sha| sha.to_ascii_lowercase().starts_with(prefix.as_str())),
            Matcher::Branch(handle) => self.matches_branch(handle),
            Matcher::Id(fragment) => self.ids.iter().any(|id| id.contains(fragment.as_str())),
        }
    }

    /// A branch matches by name or by its slug; a `repo@branch-slug` handle
    /// matches when a recorded repo and branch form that worktree handle, or
    /// when a recorded worktree directory is named by it.
    fn matches_branch(&self, handle: &str) -> bool {
        if self
            .branches
            .iter()
            .any(|branch| branch == handle || branch_slug(branch) == handle)
        {
            return true;
        }
        if !handle.contains('@') {
            return false;
        }
        let repo_names = self
            .repos
            .iter()
            .flat_map(|repo| [repo.as_str(), repo.rsplit('/').next().unwrap_or(repo)])
            .collect::<Vec<_>>();
        let handle_lower = handle.to_ascii_lowercase();
        repo_names.iter().any(|repo| {
            self.branches.iter().any(|branch| {
                crate::worktree::handle_for_branch(repo, branch).to_ascii_lowercase()
                    == handle_lower
            })
        }) || self.worktrees.iter().any(|worktree| {
            worktree
                .trim_end_matches(['/', '\\'])
                .rsplit(['/', '\\'])
                .next()
                .is_some_and(|name| name == handle)
        })
    }
}

/// The slug worktree creation gives a branch, from the worktree handle owner.
fn branch_slug(branch: &str) -> String {
    crate::worktree::handle_for_branch("", branch)
        .trim_start_matches('@')
        .to_string()
}

impl TaskRef {
    fn matches(&self, candidate: &TaskRef) -> bool {
        let same = |query: &Option<String>, value: &Option<String>| {
            query.as_deref().is_none_or(|query| {
                value
                    .as_deref()
                    .is_some_and(|value| value.eq_ignore_ascii_case(query))
            })
        };
        self.number == candidate.number
            && same(&self.owner, &candidate.owner)
            && same(&self.repo, &candidate.repo)
    }
}

fn run_find_match(run: &RunRecord, matched_by: Vec<RunHandleKind>) -> RunFindMatch {
    let facts = RunFacts::of(run);
    RunFindMatch {
        id: run.id.clone(),
        kind: run.kind.clone(),
        status: run.status.clone(),
        repo: facts.repos.first().cloned(),
        task_url: facts.task_urls.first().cloned(),
        head_sha: facts
            .published_shas
            .first()
            .or_else(|| facts.shas.first())
            .cloned(),
        placement: placement(run),
        created_at: run.started_at.clone(),
        matched_by,
        commands: RunFindCommands {
            show: format!("homeboy runs show {}", run.id),
            artifacts: format!("homeboy runs artifacts {}", run.id),
        },
    }
}

/// Where the run executed, from its recorded runner lineage.
fn placement(run: &RunRecord) -> String {
    let meta = &run.metadata_json;
    let runner = strings(
        meta,
        &[
            "/agent_task_run/lab_handoff/runner_id",
            "/agent_task_run/runner_binding/runner_id",
            "/lab/runner/id",
            "/lab/runner_id",
            "/runner_id",
        ],
    )
    .into_iter()
    .next();
    if let Some(runner) = runner {
        return format!("runner:{runner}");
    }
    if !strings(meta, &["/agent_task_run/remote_run_id", "/remote_run_id"]).is_empty() {
        return "remote".to_string();
    }
    "local".to_string()
}

/// `cook_delivery` publication receipts, in the shapes the writer records.
fn publication_pointers() -> [&'static str; 2] {
    [
        "/agent_task_run/metadata/cook_delivery/delivery/publication",
        "/agent_task_run/metadata/cook_delivery/outcome/publication",
    ]
}

fn strings(meta: &Value, pointers: &[&str]) -> Vec<String> {
    strings_owned(meta, pointers.iter().map(|pointer| pointer.to_string()))
}

fn strings_owned(meta: &Value, pointers: impl IntoIterator<Item = String>) -> Vec<String> {
    pointers
        .into_iter()
        .filter_map(|pointer| meta.pointer(&pointer).and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
}

fn prefixed(meta: &Value, prefix: &str, pointers: &[&str]) -> Vec<String> {
    strings_owned(
        meta,
        pointers.iter().map(|pointer| format!("{prefix}{pointer}")),
    )
}

fn array_field(meta: &Value, pointer: &str, field: &str) -> Vec<String> {
    meta.pointer(pointer)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get(field).and_then(Value::as_str))
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .collect()
}

/// `<scheme>://<host>/<owner>/<repo>/(pull|pulls|issues)/<N>[/...]`.
fn parse_task_url(url: &str) -> Option<TaskRef> {
    let path = url.split_once("://").map_or(url, |(_, rest)| rest);
    let path = path.split(['?', '#']).next()?;
    let segments = path
        .split('/')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();
    let [_host, owner, repo, kind, number, ..] = segments.as_slice() else {
        return None;
    };
    if !matches!(*kind, "pull" | "pulls" | "issues") {
        return None;
    }
    Some(TaskRef {
        owner: Some((*owner).to_string()),
        repo: Some((*repo).to_string()),
        number: number.parse().ok()?,
    })
}

/// `owner/repo#N` or `repo#N`.
fn parse_repo_ref(query: &str) -> Option<TaskRef> {
    let (left, number) = query.rsplit_once('#')?;
    let number = number.parse().ok()?;
    let (owner, repo) = match left.split_once('/') {
        Some((owner, repo)) if !owner.is_empty() && !repo.is_empty() && !repo.contains('/') => {
            (Some(owner.to_string()), repo.to_string())
        }
        None if !left.is_empty() => (None, left.to_string()),
        _ => return None,
    };
    Some(TaskRef {
        owner,
        repo: Some(repo),
        number,
    })
}

fn normalize_url(url: &str) -> String {
    url.split('#')
        .next()
        .unwrap_or(url)
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn agent_task(id: &str, started_at: &str, metadata: Value) -> RunRecord {
        RunRecord {
            id: id.to_string(),
            kind: "agent-task".to_string(),
            started_at: started_at.to_string(),
            status: "running".to_string(),
            command: Some("homeboy agent-task".to_string()),
            metadata_json: json!({ "agent_task_run": metadata }),
            ..Default::default()
        }
    }

    fn fixture_runs() -> Vec<RunRecord> {
        vec![
            agent_task(
                "agent-task-7f3e2a10-cook",
                "2026-12-06T10:00:00Z",
                json!({
                    "run_id": "agent-task-7f3e2a10-cook",
                    "plan_id": "plan-ssi",
                    "submission": {"repository": {"component_id": "importer-component"}},
                    "candidate": {
                        "base_sha": "1111aaaa2222bbbb",
                        "candidate_sha": "6cb73e9d0011",
                    },
                    "runner_binding": {"runner_id": "homeboy-lab", "job_id": "daemon-job-51c2"},
                    "remote_run_id": "remote-run-88d4",
                    "metadata": {
                        "cook_delivery": {"artifacts": {"finalization": {"head": "fix/3674-import"}}},
                        "activity_contexts": [{
                            "task_url": "https://github.com/Automattic/static-site-importer/pull/3674",
                            "repository": "Automattic/static-site-importer",
                            "worktree": "/lab/worktrees/static-site-importer@fix-3674-import",
                        }],
                    },
                }),
            ),
            agent_task(
                "agent-task-0b9c-older",
                "2026-12-01T10:00:00Z",
                json!({
                    "run_id": "agent-task-0b9c-older",
                    "plan_id": "plan-other",
                    "metadata": {
                        "activity_contexts": [{
                            "task_url": "https://github.com/Extra-Chill/homeboy/issues/3674",
                            "repository": "Extra-Chill/homeboy",
                        }],
                        "cook_delivery": {"outcome": {"publication": {
                            "pushed_sha": "abcdef123456",
                            "pr_url": "https://github.com/Extra-Chill/homeboy/pull/3700",
                        }}},
                    },
                }),
            ),
            RunRecord {
                id: "bench-20260101".to_string(),
                kind: "bench".to_string(),
                started_at: "2026-11-01T10:00:00Z".to_string(),
                status: "pass".to_string(),
                component_id: Some("homeboy".to_string()),
                git_sha: Some("deadbeef0000".to_string()),
                metadata_json: json!({}),
                ..Default::default()
            },
        ]
    }

    #[test]
    fn runs_find_resolves_each_handle_type_from_the_run_store() {
        crate::test_support::with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().expect("store");
            for run in fixture_runs() {
                store.import_run(&run).expect("import fixture run");
            }

            // (query, expected ids newest first, expected reading of the first match)
            let cases: &[(&str, &[&str], Option<RunHandleKind>)] = &[
                (
                    "https://github.com/Automattic/static-site-importer/pull/3674",
                    &["agent-task-7f3e2a10-cook"],
                    Some(RunHandleKind::TaskRef),
                ),
                (
                    "static-site-importer#3674",
                    &["agent-task-7f3e2a10-cook"],
                    Some(RunHandleKind::TaskRef),
                ),
                (
                    "Extra-Chill/homeboy#3700",
                    &["agent-task-0b9c-older"],
                    Some(RunHandleKind::TaskRef),
                ),
                (
                    "3674",
                    &["agent-task-7f3e2a10-cook", "agent-task-0b9c-older"],
                    Some(RunHandleKind::TaskRef),
                ),
                (
                    "6cb73",
                    &["agent-task-7f3e2a10-cook"],
                    Some(RunHandleKind::ShaPrefix),
                ),
                (
                    "abcdef1",
                    &["agent-task-0b9c-older"],
                    Some(RunHandleKind::ShaPrefix),
                ),
                (
                    "deadbeef",
                    &["bench-20260101"],
                    Some(RunHandleKind::ShaPrefix),
                ),
                (
                    "static-site-importer@fix-3674-import",
                    &["agent-task-7f3e2a10-cook"],
                    Some(RunHandleKind::Branch),
                ),
                (
                    "fix/3674-import",
                    &["agent-task-7f3e2a10-cook"],
                    Some(RunHandleKind::Branch),
                ),
                (
                    "7f3e2a10",
                    &["agent-task-7f3e2a10-cook"],
                    Some(RunHandleKind::IdFragment),
                ),
                (
                    "daemon-job-51c2",
                    &["agent-task-7f3e2a10-cook"],
                    Some(RunHandleKind::IdFragment),
                ),
                (
                    "remote-run-88d4",
                    &["agent-task-7f3e2a10-cook"],
                    Some(RunHandleKind::IdFragment),
                ),
                (
                    "plan-other",
                    &["agent-task-0b9c-older"],
                    Some(RunHandleKind::IdFragment),
                ),
                (
                    "importer-component@fix-3674-import",
                    &["agent-task-7f3e2a10-cook"],
                    Some(RunHandleKind::Branch),
                ),
                ("no-such-handle", &[], None),
                ("other-repo#3674", &[], None),
            ];
            for (query, expected, reading) in cases {
                let report = find_runs(&store, query, RUN_FIND_DEFAULT_LIMIT).expect(query);
                let ids = report
                    .runs
                    .iter()
                    .map(|run| run.id.as_str())
                    .collect::<Vec<_>>();
                assert_eq!(ids, *expected, "query {query}");
                assert_eq!(report.matched_runs, expected.len(), "query {query}");
                assert_eq!(
                    report.runs.first().map(|run| run.matched_by[0]),
                    *reading,
                    "query {query}"
                );
                assert!(report.search.complete, "query {query}");
            }

            let report = find_runs(&store, "6cb73", 1).expect("find");
            let run = &report.runs[0];
            assert_eq!(run.repo.as_deref(), Some("Automattic/static-site-importer"));
            assert_eq!(
                run.task_url.as_deref(),
                Some("https://github.com/Automattic/static-site-importer/pull/3674")
            );
            assert_eq!(run.head_sha.as_deref(), Some("6cb73e9d0011"));
            assert_eq!(run.placement, "runner:homeboy-lab");
            assert_eq!(run.created_at, "2026-12-06T10:00:00Z");
            assert_eq!(
                run.commands.show,
                "homeboy runs show agent-task-7f3e2a10-cook"
            );
            assert_eq!(
                run.commands.artifacts,
                "homeboy runs artifacts agent-task-7f3e2a10-cook"
            );

            let bounded = find_runs(&store, "3674", 1).expect("find");
            assert_eq!(bounded.runs.len(), 1);
            assert!(bounded.truncated);

            assert!(find_runs(&store, "  ", 5).is_err());

            // `runs find --runner` reads the same resolver through the daemon
            // API; `find` must not be routed as a run id.
            let response = crate::http_api::handle(crate::http_api::HttpApiRequest {
                method: crate::http_api::HttpMethod::Get,
                path: "/runs/find?q=6cb73&limit=1".to_string(),
                body: None,
            })
            .expect("daemon runs find");
            let remote: RunFindReport =
                serde_json::from_value(response.body["report"].clone()).expect("report");
            assert_eq!(remote, report);
        });
    }
}
