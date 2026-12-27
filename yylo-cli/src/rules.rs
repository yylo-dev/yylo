use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RulesReport {
    pub agents_md_path: Option<PathBuf>,
    pub bytes: usize,
    pub approx_tokens: usize,
    pub over_budget: bool,
    pub duplicate_files: Vec<String>,
}

const DUPLICATE_CANDIDATES: &[&str] = &[
    "CLAUDE.md",
    ".yylo/rules.md",
    "GEMINI.md",
    ".cursorrules",
];

/// Inspects project instruction files (`AGENTS.md`) against the configured token budget
/// (`bytes / 4` approximation) and detects competing duplicate rule files.
///
/// Symlinks pointing to `AGENTS.md` (e.g. `CLAUDE.md -> AGENTS.md`) are canonicalized and
/// excluded so intentional single-source symlinks are not falsely flagged as duplicates.
pub fn inspect_project_rules(project_root: &Path, max_tokens: usize) -> RulesReport {
    let agents_path = project_root.join("AGENTS.md");
    let (agents_md_path, bytes) = match fs::metadata(&agents_path) {
        Ok(meta) if meta.is_file() => (Some(agents_path), meta.len() as usize),
        _ => (None, 0),
    };

    let canonical_agents = agents_md_path
        .as_deref()
        .and_then(|p| fs::canonicalize(p).ok());

    let approx_tokens = bytes / 4;
    let over_budget = agents_md_path.is_some() && approx_tokens > max_tokens;

    let existing_alts: Vec<String> = DUPLICATE_CANDIDATES
        .iter()
        .filter(|rel| {
            let candidate = project_root.join(rel);
            let is_file = fs::metadata(&candidate)
                .map(|m| m.is_file())
                .unwrap_or(false);
            if !is_file {
                return false;
            }
            if let (Some(ref canon_agents), Ok(canon_cand)) =
                (&canonical_agents, fs::canonicalize(&candidate))
            {
                if &canon_cand == canon_agents {
                    return false;
                }
            }
            true
        })
        .map(|s| (*s).to_string())
        .collect();

    // Report duplicates alongside AGENTS.md, or if multiple competing alternative rule files exist.
    let duplicate_files = if agents_md_path.is_some() || existing_alts.len() > 1 {
        existing_alts
    } else {
        Vec::new()
    };

    RulesReport {
        agents_md_path,
        bytes,
        approx_tokens,
        over_budget,
        duplicate_files,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("yylo-rules-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_agents_md_reports_clean_zeroes() {
        let dir = temp_dir("missing");
        let report = inspect_project_rules(&dir, 500);
        assert_eq!(report.agents_md_path, None);
        assert_eq!(report.bytes, 0);
        assert_eq!(report.approx_tokens, 0);
        assert!(!report.over_budget);
        assert!(report.duplicate_files.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_budget_and_duplicate_rule_files() {
        let dir = temp_dir("budget");
        let agents_body = "a".repeat(2400); // 600 approx tokens
        fs::write(dir.join("AGENTS.md"), &agents_body).unwrap();
        fs::write(dir.join("CLAUDE.md"), "# Duplicate").unwrap();
        fs::create_dir_all(dir.join(".yylo")).unwrap();
        fs::write(dir.join(".yylo/rules.md"), "# Duplicate 2").unwrap();

        let report = inspect_project_rules(&dir, 500);
        assert_eq!(report.agents_md_path, Some(dir.join("AGENTS.md")));
        assert_eq!(report.bytes, 2400);
        assert_eq!(report.approx_tokens, 600);
        assert!(report.over_budget);
        assert_eq!(
            report.duplicate_files,
            vec!["CLAUDE.md".to_string(), ".yylo/rules.md".to_string()]
        );

        let ok_report = inspect_project_rules(&dir, 600);
        assert!(!ok_report.over_budget);

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_to_agents_md_is_not_flagged_as_duplicate() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("symlink");
        fs::write(dir.join("AGENTS.md"), "# Single Source of Truth\n").unwrap();
        symlink(dir.join("AGENTS.md"), dir.join("CLAUDE.md")).unwrap();
        fs::write(dir.join("GEMINI.md"), "# Competing rules\n").unwrap();

        let report = inspect_project_rules(&dir, 500);
        assert_eq!(report.duplicate_files, vec!["GEMINI.md".to_string()]);

        let _ = fs::remove_dir_all(&dir);
    }
}
