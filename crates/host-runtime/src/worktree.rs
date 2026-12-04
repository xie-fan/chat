use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeInfo { pub path: PathBuf, pub branch: String, pub base_branch: Option<String> }

pub fn ensure_worktree(repo_cwd: &Path, task_id: &str, base_branch: Option<&str>) -> Result<WorktreeInfo, String> {
    let repo = repo_cwd.canonicalize().map_err(|e| format!("仓库路径无效：{e}"))?;
    #[cfg(windows)]
    let repo = {
        let raw = repo.to_string_lossy().into_owned();
        raw.strip_prefix(r"\\?\").map(PathBuf::from).unwrap_or(repo)
    };
    let repo_name = repo.file_name().and_then(|name| name.to_str()).unwrap_or("repo");
    let short = task_id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(24).collect::<String>();
    if short.is_empty() { return Err("task_id 不能为空".into()); }
    let branch = format!("chat/task-{short}");
    let parent = repo.parent().ok_or_else(|| "仓库缺少父目录".to_string())?.join(".chat-worktrees");
    std::fs::create_dir_all(&parent).map_err(|e| format!("创建 worktree 目录失败：{e}"))?;
    let path = parent.join(format!("{repo_name}-{short}"));
    let list = git(&repo, &["worktree", "list", "--porcelain"])?;
    let path_s = path.to_string_lossy().replace('\\', "/");
    if list.lines().collect::<Vec<_>>().windows(2).any(|pair| pair[0].strip_prefix("worktree ").is_some_and(|p| p.replace('\\', "/") == path_s) || pair.get(1).is_some_and(|line| line == &format!("branch refs/heads/{branch}"))) {
        return Ok(WorktreeInfo { path, branch, base_branch: base_branch.map(str::to_string) });
    }
    let mut args = vec!["worktree", "add", "-B", &branch, path.to_str().ok_or_else(|| "worktree 路径无效".to_string())?];
    if let Some(base) = base_branch { args.push(base); }
    git(&repo, &args)?;
    Ok(WorktreeInfo { path, branch, base_branch: base_branch.map(str::to_string) })
}

pub fn remove_worktree(repo_cwd: &Path, worktree_path: &Path) -> Result<(), String> { git(repo_cwd, &["worktree", "remove", "--force", worktree_path.to_str().ok_or_else(|| "worktree 路径无效".to_string())?]).map(|_| ()) }

fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git").arg("-c").arg("core.hooksPath=").arg("-c").arg("core.fsmonitor=false").arg("-C").arg(repo).args(args).output().map_err(|e| format!("启动 git 失败：{e}"))?;
    if !output.status.success() { return Err(String::from_utf8_lossy(&output.stderr).trim().to_string()); }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn create_and_remove_worktree() {
        let root = std::env::temp_dir().join(format!("wt-{}", uuid::Uuid::new_v4())); std::fs::create_dir_all(&root).unwrap();
        Command::new("git").args(["-C", root.to_str().unwrap(), "init"]).output().unwrap(); Command::new("git").args(["-C", root.to_str().unwrap(), "config", "user.email", "test@example.com"]).output().unwrap(); Command::new("git").args(["-C", root.to_str().unwrap(), "config", "user.name", "test"]).output().unwrap(); std::fs::write(root.join("README"), "x").unwrap(); Command::new("git").args(["-C", root.to_str().unwrap(), "add", "."]).output().unwrap(); Command::new("git").args(["-C", root.to_str().unwrap(), "commit", "-m", "init"]).output().unwrap();
        let info = ensure_worktree(&root, "abc", None).unwrap(); assert!(info.path.exists()); remove_worktree(&root, &info.path).unwrap(); assert!(!info.path.exists()); let _ = std::fs::remove_dir_all(root);
    }
}
