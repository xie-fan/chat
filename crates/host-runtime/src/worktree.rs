use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    pub branch: String,
    pub base_branch: Option<String>,
}

fn repo_locks() -> &'static Mutex<HashMap<PathBuf, Arc<Mutex<()>>>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}
fn lock_for(repo: &Path) -> Arc<Mutex<()>> {
    let key = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let mut locks = repo_locks().lock().unwrap();
    locks
        .entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

pub fn ensure_worktree(
    repo_cwd: &Path,
    task_id: &str,
    base_branch: Option<&str>,
) -> Result<WorktreeInfo, String> {
    let lock = lock_for(repo_cwd);
    let _guard = lock.lock().map_err(|_| "worktree 锁已损坏".to_string())?;
    let repo = repo_cwd
        .canonicalize()
        .map_err(|e| format!("仓库路径无效：{e}"))?;
    #[cfg(windows)]
    let repo = {
        let raw = repo.to_string_lossy().into_owned();
        raw.strip_prefix(r"\\?\").map(PathBuf::from).unwrap_or(repo)
    };
    let repo_name = repo
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("repo");
    let short = task_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(24)
        .collect::<String>();
    if short.is_empty() {
        return Err("task_id 不能为空".into());
    }
    let branch = format!("chat/task-{short}");
    let parent = repo
        .parent()
        .ok_or_else(|| "仓库缺少父目录".to_string())?
        .join(".chat-worktrees");
    std::fs::create_dir_all(&parent).map_err(|e| format!("创建 worktree 目录失败：{e}"))?;
    let path = parent.join(format!("{repo_name}-{short}"));
    let list = git(&repo, &["worktree", "list", "--porcelain"])?;
    let path_s = path.to_string_lossy().replace('\\', "/");
    if list.lines().any(|line| {
        line.strip_prefix("worktree ")
            .is_some_and(|p| p.replace('\\', "/") == path_s)
    }) || list
        .lines()
        .any(|line| line == &format!("branch refs/heads/{branch}"))
    {
        return Ok(WorktreeInfo {
            path,
            branch,
            base_branch: base_branch.map(str::to_string),
        });
    }
    let mut args = vec![
        "worktree",
        "add",
        "-B",
        &branch,
        path.to_str()
            .ok_or_else(|| "worktree 路径无效".to_string())?,
    ];
    if let Some(base) = base_branch {
        args.push(base);
    }
    git(&repo, &args)?;
    Ok(WorktreeInfo {
        path,
        branch,
        base_branch: base_branch.map(str::to_string),
    })
}

pub fn remove_worktree(repo_cwd: &Path, worktree_path: &Path) -> Result<(), String> {
    let lock = lock_for(repo_cwd);
    let _guard = lock.lock().map_err(|_| "worktree 锁已损坏".to_string())?;
    if worktree_path.exists() {
        let status = git(worktree_path, &["status", "--porcelain"])?;
        if !status.trim().is_empty() {
            return Err("worktree 存在未提交改动，已拒绝清理；请先提交或手动处理".into());
        }
    }
    git(
        repo_cwd,
        &[
            "worktree",
            "remove",
            worktree_path
                .to_str()
                .ok_or_else(|| "worktree 路径无效".to_string())?,
        ],
    )
    .map(|_| ())
}

pub fn merge_worktree_checked(
    repo_cwd: &Path,
    worktree_path: Option<&Path>,
    branch: &str,
) -> Result<String, String> {
    merge_worktree_into_target(repo_cwd, worktree_path, branch, None)
}

pub fn merge_worktree_into_target(
    repo_cwd: &Path,
    worktree_path: Option<&Path>,
    branch: &str,
    target_branch: Option<&str>,
) -> Result<String, String> {
    let lock = lock_for(repo_cwd);
    let _guard = lock.lock().map_err(|_| "worktree 锁已损坏".to_string())?;
    if let Some(wt) = worktree_path.filter(|p| p.exists()) {
        let status = git(wt, &["status", "--porcelain"])?;
        if !status.trim().is_empty() {
            return Err(
                "worktree 存在未提交改动，请先在 worktree 目录提交后再合回主工作区".into(),
            );
        }
    }
    if git(repo_cwd, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]).is_ok() {
        return Err("主工作区当前已有未完成的合并（MERGE_HEAD），请先处理后再试".into());
    }
    let mut switched_from: Option<(bool, String)> = None;
    if let Some(target) = target_branch.map(str::trim).filter(|s| !s.is_empty()) {
        if target.starts_with('-') {
            return Err(format!("无效的目标分支名：{target}"));
        }
        let current = git(repo_cwd, &["rev-parse", "--abbrev-ref", "HEAD"])?
            .trim()
            .to_string();
        let is_detached = current == "HEAD";
        let orig_ref = if is_detached {
            git(repo_cwd, &["rev-parse", "HEAD"])?.trim().to_string()
        } else {
            current.clone()
        };
        if is_detached || current != target {
            let repo_status = git(repo_cwd, &["status", "--porcelain"])?;
            if !repo_status.trim().is_empty() {
                return Err(format!(
                    "主工作区存在未提交改动，无法切换到目标分支 {target}"
                ));
            }
            git(repo_cwd, &["checkout", target])
                .map_err(|e| format!("切换到目标分支 {target} 失败：{e}"))?;
            switched_from = Some((is_detached, orig_ref));
        }
    }
    let restore_head = |switched: Option<(bool, String)>| -> Result<(), String> {
        let Some((is_detached, orig_ref)) = switched else {
            return Ok(());
        };
        let res = if is_detached {
            git(repo_cwd, &["checkout", "--detach", &orig_ref])
        } else {
            git(repo_cwd, &["checkout", &orig_ref])
        };
        res.map(|_| ())
            .map_err(|e| format!("恢复主工作区原分支 {orig_ref} 失败：{e}"))
    };
    match git(repo_cwd, &["merge", "--no-ff", branch]) {
        Ok(output) => {
            restore_head(switched_from)?;
            Ok(output)
        }
        Err(error) => {
            if git(repo_cwd, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]).is_ok() {
                let _ = git(repo_cwd, &["merge", "--abort"]);
            }
            let _ = restore_head(switched_from);
            Err(format!("合并分支 {branch} 失败：{error}"))
        }
    }
}

pub fn merge_worktree_into_main(repo_cwd: &Path, branch: &str) -> Result<String, String> {
    merge_worktree_checked(repo_cwd, None, branch)
}
fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-c")
        .arg("core.hooksPath=")
        .arg("-c")
        .arg("core.fsmonitor=false")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|e| format!("启动 git 失败：{e}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}
