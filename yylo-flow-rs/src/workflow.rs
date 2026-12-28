//! Zero-dependency declarative TOML DAG workflow parser, validator, slicer, and template renderer.
//!
//! Replaces the 4,874-LOC legacy Python/Bash `workflow_runner.sh` with a sub-millisecond
//! native Rust DAG engine reusing `yylo-flow`'s built-in TOML primitives.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::config::{
    is_array_closed, parse_toml_bool, parse_toml_string, parse_toml_string_array, parse_toml_u64,
    strip_toml_comment,
};
use crate::git;
use crate::lock;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowSpec {
    pub name: String,
    pub parallel: Option<usize>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub timeout_secs: Option<u64>,
    pub continue_on_error: Option<bool>,
    pub vars: BTreeMap<String, String>,
    pub steps: Vec<StepSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepSpec {
    pub id: String,
    pub depends_on: Vec<String>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub prompt: Option<String>,
    pub cmd: Option<String>,
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub paths: Vec<String>,
    pub task: Option<String>,
    pub check: bool,
    pub retries: u32,
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionPlan {
    pub workflow_name: String,
    pub order: Vec<String>,
    pub waves: Vec<Vec<String>>,
    pub steps: BTreeMap<String, StepSpec>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Root,
    Vars,
    Step(usize),
}

/// Parse a declarative `.toml` workflow file into a validated `WorkflowSpec`.
pub fn parse_workflow_toml(src: &str) -> Result<WorkflowSpec, String> {
    let mut spec = WorkflowSpec {
        name: String::new(),
        parallel: None,
        harness: None,
        model: None,
        timeout_secs: None,
        continue_on_error: None,
        vars: BTreeMap::new(),
        steps: Vec::new(),
    };

    let lines: Vec<&str> = src.lines().collect();
    let mut idx = 0usize;
    let mut section = Section::Root;

    while idx < lines.len() {
        let line_no = idx + 1;
        let raw_line = lines[idx];
        let stripped = strip_toml_comment(raw_line).trim();
        idx += 1;

        if stripped.is_empty() {
            continue;
        }

        if stripped.starts_with("[[") && stripped.ends_with("]]") {
            let name = stripped[2..stripped.len() - 2].trim();
            match name {
                "step" | "stage" => {
                    spec.steps.push(StepSpec {
                        id: String::new(),
                        depends_on: Vec::new(),
                        harness: None,
                        model: None,
                        prompt: None,
                        cmd: None,
                        argv: Vec::new(),
                        cwd: None,
                        paths: Vec::new(),
                        task: None,
                        check: false,
                        retries: 0,
                        timeout_secs: None,
                    });
                    section = Section::Step(spec.steps.len() - 1);
                }
                other => {
                    return Err(format!(
                        "workflow line {line_no}: unknown array table [[{other}]] (expected [[step]] or [[stage]])"
                    ));
                }
            }
            continue;
        }

        if stripped.starts_with('[') && stripped.ends_with(']') {
            let name = stripped[1..stripped.len() - 1].trim();
            match name {
                "vars" => section = Section::Vars,
                other => {
                    return Err(format!(
                        "workflow line {line_no}: unknown section [{other}] (expected [vars])"
                    ));
                }
            }
            continue;
        }

        let (raw_key, raw_val_first) = stripped
            .split_once('=')
            .ok_or_else(|| format!("workflow line {line_no}: expected 'key = value'"))?;
        let key = raw_key.trim();
        if key.is_empty() {
            return Err(format!("workflow line {line_no}: empty key"));
        }

        // Handle multi-line basic (`"""..."""`) and literal (`'''...'''`) strings using raw
        // unstripped lines so `#` inside multi-line prompts or shell scripts is preserved verbatim.
        let raw_after_eq = raw_line
            .split_once('=')
            .map(|(_, rhs)| rhs.trim_start())
            .unwrap_or("");
        let multiline_delim = if raw_after_eq.starts_with("\"\"\"") {
            Some("\"\"\"")
        } else if raw_after_eq.starts_with("'''") {
            Some("'''")
        } else {
            None
        };
        let (val_owned, is_multiline_str) = if let Some(delim) = multiline_delim {
            let after_open = &raw_after_eq[3..];
            let mut body = String::new();
            // Per TOML spec, a newline immediately after opening delimiter is trimmed.
            if let Some((content_end, close_end)) = find_multiline_close(after_open, delim) {
                body.push_str(&after_open[..content_end]);
                let trailing = strip_toml_comment(&after_open[close_end..]).trim();
                if !trailing.is_empty() {
                    return Err(format!(
                        "workflow line {line_no}: unexpected trailing tokens after '{delim}': {trailing:?}"
                    ));
                }
            } else {
                if !after_open.is_empty() {
                    body.push_str(after_open);
                    body.push('\n');
                }
                let mut closed = false;
                while idx < lines.len() {
                    let next_raw = lines[idx];
                    idx += 1;
                    if let Some((content_end, close_end)) = find_multiline_close(next_raw, delim) {
                        body.push_str(&next_raw[..content_end]);
                        let trailing = strip_toml_comment(&next_raw[close_end..]).trim();
                        if !trailing.is_empty() {
                            return Err(format!(
                                "workflow line {idx}: unexpected trailing tokens after '{delim}': {trailing:?}"
                            ));
                        }
                        closed = true;
                        break;
                    }
                    body.push_str(next_raw);
                    body.push('\n');
                }
                if !closed {
                    return Err(format!(
                        "workflow line {line_no}: unterminated multi-line string for key '{key}'"
                    ));
                }
            }
            (body, true)
        } else {
            let mut val_buf = raw_val_first.trim().to_string();
            if val_buf.starts_with('[') {
                while !is_array_closed(&val_buf) {
                    if idx >= lines.len() {
                        return Err(format!(
                            "workflow line {line_no}: unterminated array for key '{key}'"
                        ));
                    }
                    let next_part = strip_toml_comment(lines[idx]).trim();
                    idx += 1;
                    if !next_part.is_empty() {
                        val_buf.push(' ');
                        val_buf.push_str(next_part);
                    }
                }
            }
            (val_buf, false)
        };

        let val = val_owned.trim();
        let get_str = |v: &str| -> Result<String, String> {
            if is_multiline_str {
                Ok(val_owned.clone())
            } else {
                parse_toml_string(v, line_no)
            }
        };

        match section {
            Section::Root => match key {
                "name" => spec.name = get_str(val)?,
                "parallel" => {
                    let n = parse_toml_u64(val, line_no)?;
                    if n == 0 {
                        return Err(format!("workflow line {line_no}: parallel must be >= 1"));
                    }
                    let par = usize::try_from(n).map_err(|_| {
                        format!("workflow line {line_no}: parallel value overflows usize")
                    })?;
                    spec.parallel = Some(par);
                }
                "harness" => spec.harness = Some(get_str(val)?),
                "model" => spec.model = Some(get_str(val)?),
                "timeout_secs" => {
                    let t = parse_toml_u64(val, line_no)?;
                    if t == 0 {
                        return Err(format!(
                            "workflow line {line_no}: timeout_secs must be >= 1"
                        ));
                    }
                    spec.timeout_secs = Some(t);
                }
                "continue_on_error" => spec.continue_on_error = Some(parse_toml_bool(val, line_no)?),
                _ => {
                    if val.is_empty() {
                        return Err(format!("workflow line {line_no}: missing value for '{key}'"));
                    }
                }
            },
            Section::Vars => {
                if !key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
                {
                    return Err(format!("workflow line {line_no}: invalid var key '{key}'"));
                }
                let rendered = if is_multiline_str {
                    val_owned.clone()
                } else if val.starts_with('"') || val.starts_with('\'') {
                    parse_toml_string(val, line_no)?
                } else if val == "true" || val == "false" {
                    val.to_string()
                } else {
                    parse_toml_u64(val, line_no)?.to_string()
                };
                spec.vars.insert(key.to_string(), rendered);
            }
            Section::Step(i) => {
                let step = &mut spec.steps[i];
                match key {
                    "id" => step.id = get_str(val)?,
                    "depends_on" => step.depends_on = parse_toml_string_array(val, line_no)?,
                    "harness" => step.harness = Some(get_str(val)?),
                    "model" => step.model = Some(get_str(val)?),
                    "prompt" => step.prompt = Some(get_str(val)?),
                    "cmd" => step.cmd = Some(get_str(val)?),
                    "argv" => step.argv = parse_toml_string_array(val, line_no)?,
                    "cwd" => step.cwd = Some(get_str(val)?),
                    "paths" => {
                        let raw_paths = parse_toml_string_array(val, line_no)?;
                        let mut clean = Vec::with_capacity(raw_paths.len());
                        for p in raw_paths {
                            clean.push(
                                git::validate_sparse_path(&p)
                                    .map_err(|e| format!("workflow line {line_no}: {e}"))?,
                            );
                        }
                        step.paths = clean;
                    }
                    "task" => step.task = Some(get_str(val)?),
                    "check" => step.check = parse_toml_bool(val, line_no)?,
                    "retries" => {
                        let r = parse_toml_u64(val, line_no)?;
                        step.retries = u32::try_from(r)
                            .map_err(|_| format!("workflow line {line_no}: retries overflow"))?;
                    }
                    "timeout_secs" => {
                        let t = parse_toml_u64(val, line_no)?;
                        if t == 0 {
                            return Err(format!(
                                "workflow line {line_no}: timeout_secs must be >= 1"
                            ));
                        }
                        step.timeout_secs = Some(t);
                    }
                    _ => {
                        if val.is_empty() {
                            return Err(format!(
                                "workflow line {line_no}: missing value for '{key}'"
                            ));
                        }
                    }
                }
            }
        }
    }

    validate_workflow_spec(&spec)?;
    Ok(spec)
}

fn validate_workflow_spec(spec: &WorkflowSpec) -> Result<(), String> {
    if spec.steps.is_empty() {
        return Err("workflow contains no [[step]] definitions".to_string());
    }

    let mut ids = BTreeSet::new();
    for (idx, step) in spec.steps.iter().enumerate() {
        if step.id.trim().is_empty() {
            return Err(format!("workflow [[step]] #{idx} is missing required 'id'"));
        }
        lock::validate_task_id(&step.id)
            .map_err(|e| format!("workflow [[step]] #{idx}: {e}"))?;
        if !ids.insert(step.id.as_str()) {
            return Err(format!("workflow contains duplicate step id '{}'", step.id));
        }
        if let Some(ref task_id) = step.task {
            lock::validate_task_id(task_id)
                .map_err(|e| format!("workflow step '{}' invalid task id: {e}", step.id))?;
        }
        if let Some(ref raw_cwd) = step.cwd {
            validate_step_cwd_syntax(raw_cwd, &step.id)?;
        }
        if let Some(ref cmd_s) = step.cmd {
            if cmd_s.trim().is_empty() {
                return Err(format!("workflow step '{}' has empty 'cmd'", step.id));
            }
        }
        if !step.argv.is_empty() && step.argv[0].trim().is_empty() {
            return Err(format!("workflow step '{}' has empty 'argv[0]'", step.id));
        }
        let has_cmd = step.cmd.is_some();
        let has_argv = !step.argv.is_empty();
        let has_prompt = step.prompt.as_deref().is_some_and(|s| !s.trim().is_empty());
        let has_task = step.task.is_some();
        if !has_cmd && !has_argv && !has_prompt && !has_task {
            return Err(format!(
                "workflow step '{}' must define 'cmd', 'argv', 'prompt', or 'task'",
                step.id
            ));
        }
        if has_cmd && has_argv {
            return Err(format!(
                "workflow step '{}' cannot specify both 'cmd' and 'argv'",
                step.id
            ));
        }
    }

    for step in &spec.steps {
        for dep in &step.depends_on {
            if dep == &step.id {
                return Err(format!("workflow step '{}' cannot depend on itself", step.id));
            }
            if !ids.contains(dep.as_str()) {
                return Err(format!(
                    "workflow step '{}' depends_on unknown step '{}'",
                    step.id, dep
                ));
            }
        }
    }

    Ok(())
}

/// Validate DAG acyclicity, optionally slice by `--from` / `--through`, and compute
/// deterministic topological order and parallel execution waves.
pub fn build_plan(
    spec: &WorkflowSpec,
    from: Option<&str>,
    through: Option<&str>,
) -> Result<ExecutionPlan, String> {
    validate_workflow_spec(spec)?;

    let mut all_steps: BTreeMap<String, StepSpec> = BTreeMap::new();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut deps_map: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for step in &spec.steps {
        let mut dedup_deps = step.depends_on.clone();
        dedup_deps.sort();
        dedup_deps.dedup();
        let mut s = step.clone();
        s.depends_on = dedup_deps.clone();
        all_steps.insert(s.id.clone(), s);
        dependents.entry(step.id.clone()).or_default();
        deps_map.insert(step.id.clone(), dedup_deps);
    }
    for (id, deps) in &deps_map {
        for d in deps {
            dependents.entry(d.clone()).or_default().push(id.clone());
        }
    }

    // First verify the full DAG has no cycles so malformed graphs are always caught
    // even when `--from` or `--through` is used.
    let _full_waves = compute_waves(&all_steps)?;

    let active_ids: BTreeSet<String> = match (from, through) {
        (None, None) => all_steps.keys().cloned().collect(),
        (Some(start), None) => {
            if !all_steps.contains_key(start) {
                return Err(format!("--from step '{start}' does not exist in workflow"));
            }
            bfs_reach(start, &dependents)
        }
        (None, Some(end)) => {
            if !all_steps.contains_key(end) {
                return Err(format!("--through step '{end}' does not exist in workflow"));
            }
            bfs_reach(end, &deps_map)
        }
        (Some(start), Some(end)) => {
            if !all_steps.contains_key(start) {
                return Err(format!("--from step '{start}' does not exist in workflow"));
            }
            if !all_steps.contains_key(end) {
                return Err(format!("--through step '{end}' does not exist in workflow"));
            }
            let down = bfs_reach(start, &dependents);
            let up = bfs_reach(end, &deps_map);
            let inter: BTreeSet<String> = down.intersection(&up).cloned().collect();
            if inter.is_empty() {
                return Err(format!(
                    "no dependency path from --from '{start}' to --through '{end}'"
                ));
            }
            inter
        }
    };

    let mut sliced: BTreeMap<String, StepSpec> = BTreeMap::new();
    for id in &active_ids {
        let mut step = all_steps[id].clone();
        step.depends_on.retain(|d| active_ids.contains(d));
        sliced.insert(id.clone(), step);
    }

    let waves = compute_waves(&sliced)?;
    reject_concurrent_shared_tasks(&sliced)?;
    let order: Vec<String> = waves.iter().flat_map(|w| w.iter().cloned()).collect();
    let workflow_name = if spec.name.trim().is_empty() {
        "workflow".to_string()
    } else {
        spec.name.clone()
    };

    Ok(ExecutionPlan {
        workflow_name,
        order,
        waves,
        steps: sliced,
    })
}

fn bfs_reach(start: &str, adj: &BTreeMap<String, Vec<String>>) -> BTreeSet<String> {
    let mut visited = BTreeSet::new();
    let mut q = VecDeque::new();
    visited.insert(start.to_string());
    q.push_back(start.to_string());
    while let Some(cur) = q.pop_front() {
        if let Some(nexts) = adj.get(&cur) {
            for n in nexts {
                if visited.insert(n.clone()) {
                    q.push_back(n.clone());
                }
            }
        }
    }
    visited
}

fn compute_waves(steps: &BTreeMap<String, StepSpec>) -> Result<Vec<Vec<String>>, String> {
    let mut in_degree: BTreeMap<String, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for (id, step) in steps {
        in_degree.insert(id.clone(), step.depends_on.len());
        dependents.entry(id.clone()).or_default();
        for dep in &step.depends_on {
            dependents.entry(dep.clone()).or_default().push(id.clone());
        }
    }

    let mut ready: BTreeSet<String> = in_degree
        .iter()
        .filter_map(|(id, &deg)| (deg == 0).then_some(id.clone()))
        .collect();

    let mut waves: Vec<Vec<String>> = Vec::new();
    let mut placed = 0usize;

    while !ready.is_empty() {
        let wave: Vec<String> = ready.iter().cloned().collect();
        ready.clear();
        placed += wave.len();

        let mut next_ready = BTreeSet::new();
        for id in &wave {
            if let Some(children) = dependents.get(id) {
                for child in children {
                    if let Some(deg) = in_degree.get_mut(child) {
                        *deg = deg.saturating_sub(1);
                        if *deg == 0 {
                            next_ready.insert(child.clone());
                        }
                    }
                }
            }
        }
        waves.push(wave);
        ready = next_ready;
    }

    if placed != steps.len() {
        let cycle_nodes: Vec<String> = in_degree
            .into_iter()
            .filter_map(|(id, deg)| (deg > 0).then_some(id))
            .collect();
        return Err(format!(
            "workflow DAG contains a dependency cycle involving: {}",
            cycle_nodes.join(", ")
        ));
    }

    Ok(waves)
}

/// Locate closing `"""` or `'''` on `line`, handling up to 2 trailing quote characters
/// immediately preceding the closing delimiter per TOML 1.0 (e.g. `"""echo "hi""""`).
fn find_multiline_close(line: &str, delim: &str) -> Option<(usize, usize)> {
    let q = delim.as_bytes()[0];
    let bytes = line.as_bytes();
    let pos = line.find(delim)?;
    let mut end = pos + 3;
    let mut extra = 0usize;
    while extra < 2 && end < bytes.len() && bytes[end] == q {
        end += 1;
        extra += 1;
    }
    Some((pos + extra, end))
}

fn validate_step_cwd_syntax(raw_cwd: &str, step_id: &str) -> Result<(), String> {
    use std::path::{Component, Path};
    if raw_cwd.contains('\0') {
        return Err(format!("workflow step '{step_id}' cwd contains NUL byte"));
    }
    let trimmed = raw_cwd.trim();
    if trimmed.is_empty() || trimmed == "." {
        return Ok(());
    }
    let p = Path::new(trimmed);
    if p.is_absolute() || trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(format!(
            "workflow step '{step_id}' cwd '{trimmed}' must be relative to workspace"
        ));
    }
    for comp in p.components() {
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(format!(
                "workflow step '{step_id}' cwd '{trimmed}' escapes workspace"
            ));
        }
    }
    Ok(())
}

/// Reject plans where two steps bound to the same `task` ID have no ordering relationship
/// between them (which would run two parallel workers inside the same task worktree).
fn reject_concurrent_shared_tasks(steps: &BTreeMap<String, StepSpec>) -> Result<(), String> {
    let mut by_task: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (id, step) in steps {
        if let Some(ref tid) = step.task {
            by_task.entry(tid.as_str()).or_default().push(id.as_str());
        }
    }
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (id, step) in steps {
        dependents.entry(id.clone()).or_default();
        for dep in &step.depends_on {
            dependents.entry(dep.clone()).or_default().push(id.clone());
        }
    }
    for (task_id, group) in by_task {
        if group.len() < 2 {
            continue;
        }
        for i in 0..group.len() {
            let reach_i = bfs_reach(group[i], &dependents);
            for j in (i + 1)..group.len() {
                if reach_i.contains(group[j]) {
                    continue;
                }
                let reach_j = bfs_reach(group[j], &dependents);
                if reach_j.contains(group[i]) {
                    continue;
                }
                return Err(format!(
                    "workflow steps '{}' and '{}' can run concurrently on the same task '{}'; add a depends_on edge or use distinct task IDs",
                    group[i], group[j], task_id
                ));
            }
        }
    }
    Ok(())
}

/// Render `{{key}}` template placeholders in a single pass.
/// Known keys are substituted from `vars`; unknown placeholders are preserved verbatim.
/// Values containing `{{...}}` are NEVER re-expanded.
pub fn render_template(template: &str, vars: &BTreeMap<String, String>) -> String {
    if !template.contains("{{") {
        return template.to_string();
    }
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find("{{") {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 2..];
        // Handle literal leading brace(s) before a placeholder, e.g. `{{{vars.x}}}`.
        if after_open.starts_with('{') {
            out.push('{');
            rest = &rest[open + 1..];
            continue;
        }
        if let Some(close) = after_open.find("}}") {
            let inner = &after_open[..close];
            // If another `{{` appears before `}}`, treat the earlier `{{` as literal text
            // and restart matching at the inner `{{`.
            if let Some(nested) = inner.find("{{") {
                out.push_str(&rest[open..open + 2 + nested]);
                rest = &after_open[nested..];
                continue;
            }
            let key = inner.trim();
            if let Some(val) = vars.get(key) {
                out.push_str(val);
            } else {
                out.push_str(&rest[open..open + 2 + close + 2]);
            }
            rest = &after_open[close + 2..];
        } else {
            out.push_str(&rest[open..]);
            return out;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIAMOND_TOML: &str = r#"
name = "diamond-ci"
parallel = 4
harness = "pi"
model = ":fast"
timeout_secs = 120
continue_on_error = false

[vars]
pkg = "yylo-flow"
retries_hint = 2

[[step]]
id = "build"
cmd = "echo build {{vars.pkg}}"

[[step]]
id = "lint"
depends_on = ["build"]
cmd = "echo lint {{prev.build.output}}"

[[step]]
id = "test"
depends_on = ["build"]
cmd = "echo test {{vars.pkg}}"
retries = 1

[[step]]
id = "package"
depends_on = ["lint", "test"]
cmd = """
echo pack {{prev.lint.output}}
echo and {{prev.test.output}}
"""
"#;

    #[test]
    fn parse_and_plan_diamond_dag_waves() {
        let spec = parse_workflow_toml(DIAMOND_TOML).unwrap();
        assert_eq!(spec.name, "diamond-ci");
        assert_eq!(spec.parallel, Some(4));
        assert_eq!(spec.vars.get("pkg").map(String::as_str), Some("yylo-flow"));
        assert_eq!(spec.vars.get("retries_hint").map(String::as_str), Some("2"));
        assert_eq!(spec.steps.len(), 4);
        assert_eq!(spec.steps[2].retries, 1);

        let plan = build_plan(&spec, None, None).unwrap();
        assert_eq!(
            plan.waves,
            vec![
                vec!["build".to_string()],
                vec!["lint".to_string(), "test".to_string()],
                vec!["package".to_string()],
            ]
        );
        assert_eq!(plan.order, vec!["build", "lint", "test", "package"]);
    }

    #[test]
    fn rejects_cycle_and_unknown_depends_on() {
        let cyclic = r#"
[[step]]
id = "a"
depends_on = ["b"]
cmd = "true"

[[step]]
id = "b"
depends_on = ["a"]
cmd = "true"
"#;
        let spec = parse_workflow_toml(cyclic).unwrap();
        let err = build_plan(&spec, None, None).unwrap_err();
        assert!(err.contains("cycle"), "expected cycle error, got: {err}");
        assert!(err.contains("a") && err.contains("b"));

        let missing_dep = r#"
[[step]]
id = "a"
depends_on = ["ghost"]
cmd = "true"
"#;
        let err = parse_workflow_toml(missing_dep).unwrap_err();
        assert!(err.contains("unknown step 'ghost'"), "got: {err}");

        let self_dep = r#"
[[step]]
id = "a"
depends_on = ["a"]
cmd = "true"
"#;
        let err = parse_workflow_toml(self_dep).unwrap_err();
        assert!(err.contains("cannot depend on itself"), "got: {err}");
    }

    #[test]
    fn slicing_from_and_through_works() {
        let spec = parse_workflow_toml(DIAMOND_TOML).unwrap();

        let through_lint = build_plan(&spec, None, Some("lint")).unwrap();
        assert_eq!(through_lint.order, vec!["build", "lint"]);

        let from_test = build_plan(&spec, Some("test"), None).unwrap();
        assert_eq!(from_test.order, vec!["test", "package"]);
        assert!(from_test.steps["test"].depends_on.is_empty());
        assert_eq!(from_test.steps["package"].depends_on, vec!["test"]);

        let sub = build_plan(&spec, Some("lint"), Some("package")).unwrap();
        assert_eq!(sub.order, vec!["lint", "package"]);

        let impossible = build_plan(&spec, Some("lint"), Some("test")).unwrap_err();
        assert!(impossible.contains("no dependency path"), "got: {impossible}");
    }

    #[test]
    fn template_interpolation_handles_known_unknown_and_unclosed() {
        let mut vars = BTreeMap::new();
        vars.insert("task_id".to_string(), "T-42".to_string());
        vars.insert("vars.env".to_string(), "prod".to_string());
        vars.insert("prev.a.output".to_string(), "ok-1".to_string());

        assert_eq!(
            render_template("run {{ task_id }} on {{vars.env}}: {{prev.a.output}} {{unknown}}", &vars),
            "run T-42 on prod: ok-1 {{unknown}}"
        );
        assert_eq!(
            render_template("unclosed {{task_id", &vars),
            "unclosed {{task_id"
        );
    }

    #[test]
    fn template_single_pass_no_double_expansion_and_nested_braces() {
        let mut vars = BTreeMap::new();
        vars.insert("vars.a".to_string(), "{{vars.b}}".to_string());
        vars.insert("vars.b".to_string(), "EXPANDED".to_string());
        vars.insert("vars.self".to_string(), "{{vars.self}}".to_string());

        // Single-pass: expanding vars.a must NOT recursively expand {{vars.b}}!
        assert_eq!(render_template("{{vars.a}}", &vars), "{{vars.b}}");
        assert_eq!(render_template("{{vars.self}}", &vars), "{{vars.self}}");
        // Triple braces & literal preceding `{{` still match inner valid placeholder.
        assert_eq!(render_template("{{{vars.b}}}", &vars), "{EXPANDED}");
        assert_eq!(
            render_template("prefix {{ literal {{vars.b}} suffix", &vars),
            "prefix {{ literal EXPANDED suffix"
        );
    }

    #[test]
    fn rejects_empty_duplicate_unsafe_ids_cwd_traversal_and_concurrent_same_task() {
        // Empty workflow
        assert!(parse_workflow_toml("name = \"empty\"\n").is_err());

        // Duplicate step IDs
        let dup = "[[step]]\nid = \"a\"\ncmd = \"true\"\n[[step]]\nid = \"a\"\ncmd = \"true\"\n";
        assert!(parse_workflow_toml(dup).unwrap_err().contains("duplicate"));

        // Unsafe path traversal in step id, task id, and cwd
        let bad_id = "[[step]]\nid = \"../escape\"\ncmd = \"true\"\n";
        assert!(parse_workflow_toml(bad_id).is_err());
        let bad_task = "[[step]]\nid = \"ok\"\ntask = \"../bad\"\ncmd = \"true\"\n";
        assert!(parse_workflow_toml(bad_task).is_err());
        let bad_cwd_rel = "[[step]]\nid = \"ok\"\ncwd = \"../outside\"\ncmd = \"true\"\n";
        assert!(parse_workflow_toml(bad_cwd_rel).unwrap_err().contains("escapes"));
        let bad_cwd_abs = "[[step]]\nid = \"ok\"\ncwd = \"/etc\"\ncmd = \"true\"\n";
        assert!(parse_workflow_toml(bad_cwd_abs).unwrap_err().contains("relative"));

        // Explicit empty cmd or empty argv[0]
        assert!(parse_workflow_toml("[[step]]\nid = \"a\"\ncmd = \"   \"\n").is_err());
        assert!(parse_workflow_toml("[[step]]\nid = \"a\"\nargv = [\"\"]\n").is_err());

        // Concurrent steps sharing same task are rejected; sequential chain on same task allowed.
        let conc_task = r#"
[[step]]
id = "s1"
task = "T-SHARED"
cmd = "echo 1"

[[step]]
id = "s2"
task = "T-SHARED"
cmd = "echo 2"
"#;
        let spec_conc = parse_workflow_toml(conc_task).unwrap();
        assert!(build_plan(&spec_conc, None, None)
            .unwrap_err()
            .contains("concurrently on the same task"));

        let seq_task = r#"
[[step]]
id = "s1"
task = "T-SHARED"
cmd = "echo 1"

[[step]]
id = "s2"
depends_on = ["s1"]
task = "T-SHARED"
cmd = "echo 2"
"#;
        let spec_seq = parse_workflow_toml(seq_task).unwrap();
        assert_eq!(build_plan(&spec_seq, None, None).unwrap().order, vec!["s1", "s2"]);

        // Disconnected subgraphs + 4-quote multiline + literal ''' multiline
        let disconn = r#"
[[step]]
id = "a1"
cmd = """echo "hi""""

[[step]]
id = "a2"
depends_on = ["a1"]
cmd = '''echo 'literal # ok''''

[[step]]
id = "b1"
cmd = "true"
"#;
        let spec_d = parse_workflow_toml(disconn).unwrap();
        assert_eq!(spec_d.steps[0].cmd.as_deref(), Some("echo \"hi\""));
        assert_eq!(spec_d.steps[1].cmd.as_deref(), Some("echo 'literal # ok'"));
        let plan_d = build_plan(&spec_d, None, None).unwrap();
        assert_eq!(plan_d.waves.len(), 2);
        assert!(build_plan(&spec_d, Some("a1"), Some("b1")).is_err());
        assert_eq!(build_plan(&spec_d, Some("a1"), Some("a1")).unwrap().order, vec!["a1"]);
    }
}
