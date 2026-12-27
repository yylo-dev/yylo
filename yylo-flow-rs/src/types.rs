use std::path::PathBuf;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlowSurface {
    Flow,
    Task,
    Merge,
}

impl FlowSurface {
    pub fn from_argv0(argv0: &str) -> Self {
        let base = argv0
            .rsplit(|c| c == '/' || c == '\\')
            .next()
            .unwrap_or(argv0);
        let lower = base.to_ascii_lowercase();
        let no_exe = lower.strip_suffix(".exe").unwrap_or(&lower);
        let norm = no_exe
            .strip_suffix("-v1")
            .or_else(|| no_exe.strip_suffix('1'))
            .unwrap_or(no_exe);
        match norm {
            "yylo-task" | "task" => Self::Task,
            "yylo-merge" | "merge" => Self::Merge,
            _ => Self::Flow,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Flow => "yylo-flow",
            Self::Task => "yylo-task",
            Self::Merge => "yylo-merge",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HydrateSpec {
    pub cwd: String,
    pub lockfile: String,
    pub dir: String,
    pub install: Vec<String>,
    pub toolchain: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckSpec {
    pub id: String,
    pub cwd: String,
    pub argv: Vec<String>,
    pub input_paths: Vec<String>,
    pub toolchain: Vec<String>,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowConfig {
    pub target: String,
    pub worktree_root: PathBuf,
    pub cache_root: PathBuf,
    pub branch_prefix: String,
    pub auto_clean: bool,
    pub enable_rerere: bool,
    pub hydrates: Vec<HydrateSpec>,
    pub checks: Vec<CheckSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoContext {
    pub cwd: PathBuf,
    pub repo_root: PathBuf,
    pub git_common_dir: PathBuf,
    pub flow_dir: PathBuf,
    pub project_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    pub head: String,
    pub branch: Option<String>,
    pub bare: bool,
    pub detached: bool,
    pub locked: bool,
    pub lock_reason: Option<String>,
    pub prunable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairwiseConflict {
    pub task_a: String,
    pub task_b: String,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskLifecycleState {
    Working,
    Ready,
    Merged,
    Conflict,
    Unstarted,
}

impl TaskLifecycleState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Ready => "ready",
            Self::Merged => "merged",
            Self::Conflict => "conflict",
            Self::Unstarted => "unstarted",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HydrateOutcome {
    pub dir: String,
    pub cache_key: String,
    pub cache_hit: bool,
    pub method: String,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckReceipt {
    pub key: String,
    pub check_id: String,
    pub tree_oid: String,
    pub passed: bool,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub log_path: String,
    pub created_at: u64,
    pub cached: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationSummary {
    pub passed: bool,
    pub ran: usize,
    pub cached: usize,
    pub failed: usize,
    pub receipts: Vec<CheckReceipt>,
    pub failure_summary: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeOutcomeKind {
    FastForward,
    Merged,
    AlreadyMerged,
    Conflict,
    CheckFailed,
    Refused,
}

impl MergeOutcomeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FastForward => "fast_forward",
            Self::Merged => "merged",
            Self::AlreadyMerged => "already_merged",
            Self::Conflict => "conflict",
            Self::CheckFailed => "check_failed",
            Self::Refused => "refused",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeResult {
    pub task_id: String,
    pub outcome: MergeOutcomeKind,
    pub target: String,
    pub commit: Option<String>,
    pub conflicts: Vec<String>,
    pub checks_ran: usize,
    pub checks_cached: usize,
    pub ledger_projected: bool,
    pub cleaned: bool,
    pub detail: Option<String>,
}
