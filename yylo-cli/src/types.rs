use std::collections::BTreeMap;
use std::path::PathBuf;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Harness {
    Pi,
    Codex,
    Agy,
}

impl Harness {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pi" => Some(Self::Pi),
            "codex" | "cd" => Some(Self::Codex),
            "agy" | "antigravity" | "ag" => Some(Self::Agy),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pi => "pi",
            Self::Codex => "codex",
            Self::Agy => "agy",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchSurface {
    Yy,
    Yylo,
    Ypl,
    Ygg,
    Ygl,
    Ycd,
}

impl LaunchSurface {
    pub fn from_argv0(argv0: &str) -> Self {
        let leaf = argv0
            .rsplit(|c| c == '/' || c == '\\')
            .next()
            .unwrap_or(argv0);
        let lower = leaf.to_ascii_lowercase();
        let base = lower.strip_suffix(".exe").unwrap_or(lower.as_str());
        // Strip optional standalone side-by-side suffix '3' (e.g., yy3, ypl3, ygg3, ygl3, ycd3)
        let norm = base.strip_suffix('3').unwrap_or(base);
        match norm {
            "ypl" => Self::Ypl,
            "ygg" => Self::Ygg,
            "ygl" => Self::Ygl,
            "ycd" => Self::Ycd,
            "yylo" => Self::Yylo,
            _ => Self::Yy,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Yy => "yy",
            Self::Yylo => "yylo",
            Self::Ypl => "ypl",
            Self::Ygg => "ygg",
            Self::Ygl => "ygl",
            Self::Ycd => "ycd",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafeguardsConfig {
    pub deny_paths: Vec<String>,
    pub deny_commands: Vec<String>,
    pub confirm_commands: Vec<String>,
    pub max_tool_output_bytes: usize,
    pub rules_max_tokens: usize,
}

impl Default for SafeguardsConfig {
    fn default() -> Self {
        Self {
            deny_paths: vec![".env".into(), ".env.*".into(), "*.pem".into(), "*.key".into()],
            deny_commands: vec![
                "rm -rf /".into(),
                "git push --force".into(),
                "npm publish".into(),
            ],
            confirm_commands: vec!["git push".into(), "git reset --hard".into()],
            max_tool_output_bytes: 12_288, // 12 KiB cap prevents 50KB test dumps polluting context
            rules_max_tokens: 500,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub default_harness: Harness,
    pub default_models: BTreeMap<String, String>,
    /// tiers[harness][alias] -> concrete model id
    pub tiers: BTreeMap<String, BTreeMap<String, String>>,
    pub safeguards: SafeguardsConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            default_harness: Harness::Pi,
            default_models: BTreeMap::new(),
            tiers: BTreeMap::new(),
            safeguards: SafeguardsConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopePointer {
    pub harness: Harness,
    pub session_id: String,
    pub session_path: String,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub live: bool,
    pub pi_ui: bool,
    pub updated_at: u64,
    pub ref_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectContext {
    pub cwd: PathBuf,
    pub project_root: PathBuf,
    pub git_common_dir: Option<PathBuf>,
    pub project_hash: String,
    pub state_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchRequest {
    pub surface: LaunchSurface,
    pub harness: Option<Harness>,
    pub live: bool,
    pub pi_ui: bool,
    pub no_hooks: bool,
    pub continue_session: bool,
    pub fork: bool,
    pub ref_name: Option<String>,
    pub resume_id: Option<String>,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub prompt: Option<String>,
    pub extra_args: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitMode {
    Simple,
    Advanced,
}

impl InitMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "simple" => Some(Self::Simple),
            "advanced" | "controller" => Some(Self::Advanced),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Simple => "simple",
            Self::Advanced => "advanced",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncAction {
    Push {
        ref_name: String,
        push_remote: bool,
        remote: String,
    },
    Pull {
        ref_name: String,
        fetch_remote: bool,
        remote: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookAction {
    Install { force: bool },
    PreCommit,
    PrePush { args: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandAction {
    Launch(LaunchRequest),
    Init {
        mode: Option<InitMode>,
        git_hooks: bool,
        force: bool,
    },
    Doctor {
        deps_only: bool,
    },
    Info,
    Where,
    ListSessions,
    Use { harness: Option<Harness>, model: Option<String> },
    PiAuth { args: Vec<String> },
    Checkpoint {
        label: Option<String>,
        json: bool,
    },
    Undo {
        list: bool,
        apply: bool,
        target_ref: Option<String>,
    },
    Diff {
        stat: bool,
    },
    Sync(SyncAction),
    Hook(HookAction),
    Migrate {
        apply: bool,
        include_ledger: bool,
        force: bool,
        json: bool,
    },
    Plugin { name: String, args: Vec<String> },
    Help { topic: Option<String> },
    Version,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecSpec {
    pub program: String,
    pub args: Vec<String>,
    pub env_set: Vec<(String, String)>,
    pub env_remove: Vec<String>,
    pub cwd: PathBuf,
}
