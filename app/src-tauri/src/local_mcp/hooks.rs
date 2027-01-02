//! 只在 Tauri 命令边界解析用户目录。读写计划共用同一份模板，状态检查也能发现旧路径和残缺的配置。
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

const HELPER: &str = "chat-hook-notify.mjs";
const HELPER_MANAGED: &str = "// @chat-hook-notify";
const MANAGED: &str = "// @chat-notify-managed";
const YAML_START: &str = "# >>> chat-notify-managed";
const YAML_END: &str = "# <<< chat-notify-managed <<<";
const YAML_BLOCK: &str = "# >>> chat-notify-managed v1 >>>
- insert:
    - id: chat-notify
      name: ./chat-notify.mjs
# <<< chat-notify-managed <<<
";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HarnessHookStatus {
    pub id: String,
    pub name: String,
    pub detected: bool,
    pub status: String,
    pub config_path: String,
    pub events: Vec<String>,
    pub note: Option<String>,
}

struct Harness {
    id: &'static str,
    name: &'static str,
    directories: &'static [&'static str],
    file: &'static str,
    events: &'static [&'static str],
    note: Option<&'static str>,
}

const HARNESSES: &[Harness] = &[
    Harness {
        id: "codex",
        name: "Codex",
        directories: &[".codex"],
        file: ".codex/hooks.json",
        events: &["Stop"],
        note: None,
    },
    Harness {
        id: "claude",
        name: "Claude Code",
        directories: &[".claude"],
        file: ".claude/settings.json",
        events: &["Stop", "PermissionRequest"],
        note: None,
    },
    Harness {
        id: "antigravity",
        name: "Antigravity",
        directories: &[".gemini/config", ".gemini/antigravity"],
        file: ".gemini/config/hooks.json",
        events: &["Stop"],
        note: None,
    },
    Harness {
        id: "pi",
        name: "Pi",
        directories: &[".pi/agent", ".pi"],
        file: ".pi/agent/extensions/chat-notify.ts",
        events: &["agent_end", "tool_approval_requested"],
        note: Some("安装或卸载后在 Pi 内执行 /reload 或重启 Pi 生效"),
    },
    Harness {
        id: "deepseek",
        name: "DeepSeek Harness",
        directories: &[".dsh"],
        file: ".dsh/cordis.patch.yml",
        events: &["turn/end", "approval/request"],
        note: Some("安装或卸载后需重启 DeepSeek Harness 生效"),
    },
];

impl Harness {
    fn detected(&self, home_dir: &Path) -> bool {
        self.directories
            .iter()
            .any(|dir| home_dir.join(dir).is_dir())
    }
}

fn read(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("读取 {} 失败，{e}", path.display())),
    }
}

fn write(path: &Path, content: Option<&str>) -> io::Result<()> {
    let Some(content) = content else {
        return fs::remove_file(path);
    };
    let parent = path.parent().unwrap();
    fs::create_dir_all(parent)?;
    let mut temp = NamedTempFile::new_in(parent)?;
    temp.write_all(content.as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

struct Edit {
    path: PathBuf,
    before: Option<String>,
    after: Option<String>,
}

#[derive(Default)]
struct Plan {
    managed: bool,
    edits: Vec<Edit>,
}

impl Plan {
    fn edit(&mut self, path: PathBuf, before: Option<String>, after: Option<String>) {
        if before != after {
            self.edits.push(Edit {
                path,
                before,
                after,
            });
        }
    }

    fn script(&mut self, path: PathBuf, script: String, install: bool) -> Result<(), String> {
        let before = read(&path)?;
        if let Some(text) = &before {
            if !text.starts_with(MANAGED) {
                return Err(format!(
                    "{} 不是 Chat 托管文件，已保留原文件",
                    path.display()
                ));
            }
            self.managed = true;
        }
        self.edit(path, before, install.then_some(script));
        Ok(())
    }
}

// 先校验本次操作涉及的所有文件，写入中途失败时按相反顺序还原已写入的文件。
fn commit(edits: &[Edit]) -> Result<(), String> {
    for (index, edit) in edits.iter().enumerate() {
        let result = read(&edit.path).and_then(|current| {
            if current != edit.before {
                return Err(format!("{} 已被其他程序修改，请重试", edit.path.display()));
            }
            write(&edit.path, edit.after.as_deref())
                .map_err(|e| format!("写入 {} 失败，{e}", edit.path.display()))
        });
        if let Err(mut message) = result {
            for previous in edits[..index].iter().rev() {
                if read(&previous.path).as_ref() != Ok(&previous.after)
                    || write(&previous.path, previous.before.as_deref()).is_err()
                {
                    message.push_str(&format!("，无法还原 {}", previous.path.display()));
                }
            }
            return Err(message);
        }
    }
    Ok(())
}

fn script(template: &str, config_dir: &Path) -> Result<String, String> {
    let path =
        serde_json::to_string(&config_dir.join("local-mcp.json")).map_err(|e| e.to_string())?;
    let source = template.replace("__CHAT_CONFIG__", &path);
    Ok(format!("{source}\n{}", include_str!("hooks/notify.mjs")).replace("\r\n", "\n"))
}

fn safe_command_path(path: &str, windows: bool) -> bool {
    // cmd 会展开百分号变量，sh 在双引号内仍会解析反斜杠转义。
    let platform_escape = if windows { '%' } else { '\\' };
    !path.contains(['"', '\n', '\r', '$', '\u{60}', platform_escape])
}

fn handler(harness: &Harness, helper: &Path, event: &str) -> Result<Value, String> {
    let path = helper.to_str().ok_or("Hook 脚本路径需要 UTF-8 编码")?;
    if !safe_command_path(path, cfg!(windows)) {
        return Err("Hook 脚本路径含有无法安全引用的字符".into());
    }
    let kind = if event == "Stop" { "done" } else { "approval" };
    let name = if harness.id == "claude" {
        "\"Claude Code\""
    } else {
        harness.name
    };
    let flag = if harness.id == "antigravity" {
        " --antigravity"
    } else {
        ""
    };
    let command = format!("node \"{path}\" --harness {name} --kind {kind}{flag}");
    let mut value = json!({"type": "command", "command": command});
    if harness.id != "codex" {
        value["timeout"] = json!(10);
    }
    Ok(value)
}

fn managed_command(hook: &Value) -> bool {
    hook["command"]
        .as_str()
        .is_some_and(|cmd| cmd.to_ascii_lowercase().contains(HELPER))
}

fn is_managed_antigravity_entry(val: &Value) -> bool {
    val.as_object().is_some_and(|obj| {
        obj.values().any(|entries| {
            entries
                .as_array()
                .is_some_and(|arr| arr.iter().any(managed_command))
        })
    })
}

fn merge_json(
    root: &mut Value,
    harness: &Harness,
    helper: &Path,
    install: bool,
) -> Result<bool, String> {
    let root = root.as_object_mut().ok_or("JSON 顶层必须是对象")?;
    if harness.id == "antigravity" {
        if let Some(existing) = root.get("chat-notify") {
            if !is_managed_antigravity_entry(existing) {
                if install {
                    return Err(
                        "hooks.json 中的 chat-notify 不是 Chat 托管配置，已保留原配置".into(),
                    );
                }
                return Ok(false);
            }
        }
        let had_entry = root.remove("chat-notify").is_some();
        if install {
            root.insert(
                "chat-notify".into(),
                json!({"Stop":[handler(harness, helper, "Stop")?]}),
            );
        }
        return Ok(had_entry);
    }
    if !install && !root.contains_key("hooks") {
        return Ok(false);
    }
    let hooks = root
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or("hooks 必须是对象")?;
    let mut managed = false;
    for &event in harness.events {
        if !install && !hooks.contains_key(event) {
            continue;
        }
        let groups = hooks
            .entry(event)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| format!("hooks.{event} 必须是数组"))?;
        let mut removed = 0;
        let mut position = None;
        let mut kept = 0;
        groups.retain_mut(|group| {
            let mut keep = true;
            if managed_command(group) {
                removed += 1;
                keep = false;
            } else if let Some(entries) = group.get_mut("hooks").and_then(Value::as_array_mut) {
                let count = entries.len();
                entries.retain(|entry| !managed_command(entry));
                removed += count - entries.len();
                keep = count == 0 || !entries.is_empty();
            }
            if keep {
                kept += 1;
            } else {
                position.get_or_insert(kept);
            }
            keep
        });
        managed |= removed > 0;
        if install {
            let group = json!({"matcher":"", "hooks":[handler(harness, helper, event)?]});
            groups.insert(position.unwrap_or(groups.len()), group);
        } else if removed > 0 && groups.is_empty() {
            hooks.remove(event);
        }
    }
    if managed && hooks.is_empty() && harness.id == "claude" {
        root.remove("hooks");
    }
    Ok(managed)
}

fn newline(text: &str) -> &'static str {
    if text.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

fn json_config(
    plan: &mut Plan,
    path: PathBuf,
    harness: &Harness,
    helper: &Path,
    install: bool,
) -> Result<(), String> {
    let before = read(&path)?;
    let raw = before.as_deref().unwrap_or("{}");
    let json = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut root: Value = serde_json::from_str(json)
        .map_err(|e| format!("{} 不是有效的 JSON，{e}", path.display()))?;
    let original = root.clone();
    plan.managed = merge_json(&mut root, harness, helper, install)
        .map_err(|e| format!("{}，{e}", path.display()))?;
    if root != original {
        let mut output = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
        if json.len() != raw.len() {
            output.insert(0, '\u{feff}');
        }
        if raw.ends_with('\n') || before.is_none() {
            output.push('\n');
        }
        let output = output.replace('\n', newline(raw));
        plan.edit(path, before, Some(output));
    }
    Ok(())
}

// Cordis 支持 !!js。只识别顶层序列和托管标记，用原始字节位置替换，避免重排用户配置。
fn yaml_patch(raw: &str, install: bool) -> Result<(bool, Option<String>), String> {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let eol = newline(text);
    let block = YAML_BLOCK.replace('\n', eol);
    let mut start = None;
    let mut range = None;
    let mut offset = 0;
    let mut first = None;
    let mut empty_array = None;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with(YAML_START) {
            if start.is_some() || range.is_some() {
                return Err("重复的 Chat Hook 起始标记".into());
            }
            start = Some(offset);
        } else if trimmed.starts_with("# <<< chat-notify-managed") {
            if trimmed != YAML_END {
                return Err("Chat Hook 结束标记格式错误".into());
            }
            let from = start.take().ok_or("缺少 Chat Hook 起始标记")?;
            range = Some(from..offset + line.len());
        } else if start.is_none() && !trimmed.is_empty() && !trimmed.starts_with('#') {
            if empty_array.is_some() {
                return Err("YAML 空数组后有其他配置".into());
            }
            if first.is_none() {
                first = Some(trimmed);
                if trimmed == "[]" {
                    empty_array = Some(offset..offset + line.len());
                } else if trimmed
                    .strip_prefix("[]")
                    .is_some_and(|s| s.trim_start().starts_with('#'))
                {
                    let index = offset + line.find("[]").unwrap();
                    empty_array = Some(index..index + 2);
                }
            }
        }
        offset += line.len();
    }
    if start.is_some() {
        return Err("缺少 Chat Hook 结束标记".into());
    }
    if let Some(line) = first {
        if empty_array.is_none()
            && line != "-"
            && !line.starts_with("- ")
            && !line.starts_with("-\t")
        {
            return Err("仅支持 YAML 顶层序列".into());
        }
    }

    let managed = range.is_some();
    let mut output = text.to_owned();
    if let Some(range) = range {
        if empty_array.is_some() {
            return Err("YAML 空数组与托管序列冲突".into());
        }
        output.replace_range(range, if install { &block } else { "" });
        if !install && first.is_none() {
            if output.trim().is_empty() {
                return Ok((true, None));
            }
            if !output.ends_with('\n') {
                output.push_str(eol);
            }
            output.push_str("[]");
            output.push_str(eol);
        }
    } else if install {
        if let Some(range) = empty_array {
            output.replace_range(range, "");
        }
        if output.trim().is_empty() {
            output.clear();
        }
        if !output.is_empty() && !output.ends_with('\n') {
            output.push_str(eol);
        }
        output.push_str(&block);
    }
    if text.len() != raw.len() {
        output.insert(0, '\u{feff}');
    }
    Ok((managed, Some(output)))
}

fn plan(
    config_dir: &Path,
    home_dir: &Path,
    harness: &Harness,
    install: bool,
) -> Result<Plan, String> {
    let path = home_dir.join(harness.file);
    let mut plan = Plan::default();
    match harness.id {
        "pi" => plan.script(
            path,
            script(include_str!("hooks/pi.ts"), config_dir)?,
            install,
        )?,
        "deepseek" => {
            let before = read(&path)?;
            let (managed, after) = yaml_patch(before.as_deref().unwrap_or(""), install)
                .map_err(|e| format!("{}，{e}", path.display()))?;
            plan.script(
                path.with_file_name("chat-notify.mjs"),
                script(include_str!("hooks/deepseek.mjs"), config_dir)?,
                install,
            )?;
            if install || managed {
                plan.edit(path, before, after);
            }
            plan.managed |= managed;
            if !install {
                plan.edits.reverse();
            }
        }
        _ => {
            let helper = config_dir.join(HELPER);
            if install {
                let before = read(&helper)?;
                if let Some(ref text) = before {
                    if !text.starts_with(HELPER_MANAGED) {
                        return Err(format!(
                            "{} 不是 Chat 托管文件，已保留原文件",
                            helper.display()
                        ));
                    }
                }
                let source = script(include_str!("hooks/chat-hook-notify.mjs"), config_dir)?;
                plan.edit(helper.clone(), before, Some(source));
            }
            json_config(&mut plan, path, harness, &helper, install)?;
        }
    }
    Ok(plan)
}

pub(super) fn list(config_dir: &Path, home_dir: &Path) -> Vec<HarnessHookStatus> {
    HARNESSES
        .iter()
        .map(|harness| {
            let mut note = harness.note.map(String::from);
            let status = match plan(config_dir, home_dir, harness, true) {
                Ok(plan) if !plan.managed => "not_installed",
                Ok(plan) if plan.edits.is_empty() => "installed",
                Ok(_) => "outdated",
                Err(message) => {
                    note = Some(message);
                    "error"
                }
            };
            HarnessHookStatus {
                id: harness.id.into(),
                name: harness.name.into(),
                detected: harness.detected(home_dir),
                status: status.into(),
                config_path: home_dir
                    .join(harness.file)
                    .components()
                    .collect::<PathBuf>()
                    .display()
                    .to_string(),
                events: harness.events.iter().map(|&event| event.into()).collect(),
                note,
            }
        })
        .collect()
}

pub(super) fn change(
    config_dir: &Path,
    home_dir: &Path,
    id: &str,
    install: bool,
) -> Result<Vec<HarnessHookStatus>, String> {
    let batch = id == "all";
    if !batch && !HARNESSES.iter().any(|h| h.id == id) {
        return Err(format!("未知的 Harness，{id}"));
    }
    let mut edits = Vec::new();
    for harness in HARNESSES {
        if batch {
            if !harness.detected(home_dir) {
                continue;
            }
            if !install && !plan(config_dir, home_dir, harness, true).is_ok_and(|plan| plan.managed)
            {
                continue;
            }
        } else if id != harness.id {
            continue;
        }
        // 批量操作跳过无法安全合并的配置，返回列表保留每项错误。落盘失败仍整批回滚。
        let changes = match plan(config_dir, home_dir, harness, install) {
            Ok(changes) => changes,
            Err(_) if batch => continue,
            Err(message) => return Err(message),
        };
        for edit in changes.edits {
            // 三个命令型 Hook 共用同一份脚本。
            if !edits.iter().any(|e: &Edit| e.path == edit.path) {
                edits.push(edit);
            }
        }
    }
    commit(&edits)?;
    Ok(list(config_dir, home_dir))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OutdatedHookRefresh {
    pub harness: String,
    pub action: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 复用 list/change，仅为指定 Harness 更新可识别为 Chat 托管且状态为 outdated 的旧脚本；
/// 保留未安装、已是最新、用户自定义及损坏配置的原状态并返回反馈。
pub(crate) fn upgrade_outdated(
    config_dir: &Path,
    home_dir: &Path,
    harness_ids: &[String],
) -> Vec<OutdatedHookRefresh> {
    let mut seen = Vec::new();
    for raw in harness_ids {
        let id = raw.trim();
        if !id.is_empty() && !seen.iter().any(|s: &String| s == id) {
            seen.push(id.to_string());
        }
    }
    if seen.is_empty() {
        return Vec::new();
    }

    let mut current = list(config_dir, home_dir);
    let mut results = Vec::with_capacity(seen.len());
    for id in seen {
        let Some(entry) = current.iter().find(|h| h.id == id).cloned() else {
            results.push(OutdatedHookRefresh {
                harness: id.clone(),
                action: "error".into(),
                status: "error".into(),
                error: Some(format!("未知的 Harness，{id}")),
            });
            continue;
        };
        match entry.status.as_str() {
            "installed" => results.push(OutdatedHookRefresh {
                harness: id,
                action: "skipped_installed".into(),
                status: "installed".into(),
                error: None,
            }),
            "not_installed" => results.push(OutdatedHookRefresh {
                harness: id,
                action: "skipped_not_installed".into(),
                status: "not_installed".into(),
                error: None,
            }),
            "error" => results.push(OutdatedHookRefresh {
                harness: id,
                action: "error".into(),
                status: "error".into(),
                error: entry.note,
            }),
            "outdated" => match change(config_dir, home_dir, &id, true) {
                Ok(updated) => {
                    current = updated;
                    let next = current.iter().find(|h| h.id == id);
                    let next_status = next
                        .map(|h| h.status.clone())
                        .unwrap_or_else(|| "installed".into());
                    let action = if next_status == "installed" {
                        "upgraded".into()
                    } else {
                        "error".into()
                    };
                    let error = if action == "error" {
                        next.and_then(|h| h.note.clone())
                            .or_else(|| Some("更新旧版 Hook 后状态仍未就绪".into()))
                    } else {
                        None
                    };
                    results.push(OutdatedHookRefresh {
                        harness: id,
                        action,
                        status: next_status,
                        error,
                    });
                }
                Err(err) => results.push(OutdatedHookRefresh {
                    harness: id,
                    action: "error".into(),
                    status: "outdated".into(),
                    error: Some(err),
                }),
            },
            other => results.push(OutdatedHookRefresh {
                harness: id,
                action: "error".into(),
                status: other.to_string(),
                error: entry.note,
            }),
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_json(path: &Path) -> Value {
        let text = fs::read_to_string(path).unwrap();
        serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap()
    }

    #[test]
    fn detection_and_batch_selection_are_scoped_to_the_injected_home() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let config = dir.path().join("config");
        let initial = list(&config, &home);
        assert_eq!(initial.len(), 5);
        assert!(initial
            .iter()
            .all(|h| !h.detected && h.status == "not_installed"));
        assert_eq!(change(&config, &home, "all", true).unwrap(), initial);
        assert!(!home.exists() && !config.exists());
        assert!(change(&config, &home, "other", true).is_err());

        fs::create_dir_all(home.join(".gemini/antigravity")).unwrap();
        fs::create_dir_all(home.join(".pi")).unwrap();
        let installed = change(&config, &home, "all", true).unwrap();
        assert_eq!(
            installed
                .iter()
                .filter(|h| h.detected)
                .map(|h| h.id.as_str())
                .collect::<Vec<_>>(),
            ["antigravity", "pi"]
        );
        assert!(!home.join(".codex").exists() && !home.join(".dsh").exists());
        assert_eq!(installed[2].status, "installed");
        assert_eq!(
            installed[3].events,
            ["agent_end", "tool_approval_requested"]
        );
        assert!(installed[3].note.as_ref().unwrap().contains("/reload"));
        assert_eq!(installed[4].events, ["turn/end", "approval/request"]);
        assert!(installed[4].note.as_ref().unwrap().contains("重启"));
    }

    #[test]
    fn install_and_remove_preserve_foreign_groups_settings_and_cordis_expressions() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let config = dir.path().join("Chat 配置");
        for h in HARNESSES {
            fs::create_dir_all(home.join(h.directories[0])).unwrap();
        }
        let codex = home.join(".codex/hooks.json");
        let claude = home.join(".claude/settings.json");
        let antigravity = home.join(".gemini/config/hooks.json");
        let pi = home.join(".pi/agent/extensions/chat-notify.ts");
        let plugin = home.join(".dsh/chat-notify.mjs");
        let patch = home.join(".dsh/cordis.patch.yml");
        let helper = config.join(HELPER);
        let other = json!({
            "env":{"A":"value"},"permissions":{"allow":["Read"]},"enabledPlugins":{"example":true},
            "modelSettings":{"example":5},
            "hooks":{
                "Stop":[{"matcher":"other","hooks":[{"command":"ai-memory","type":"command"}]}],
                "SessionStart":[{"hooks":[{"command":"init"}]}],"PreToolUse":[], "PostToolUse":[],
                "PreCompact":[], "Interrupt":[], "SessionEnd":[]
            }
        });
        let mut mixed = other.clone();
        mixed["hooks"]["Stop"][0]["hooks"]
            .as_array_mut()
            .unwrap()
            .push(json!({"command":"node CHAT-HOOK-NOTIFY.MJS --old"}));
        fs::write(&codex, mixed.to_string()).unwrap();
        fs::write(&claude, format!("\u{feff}{other}\r\n")).unwrap();
        let flat = json!({"ai-memory":{"Stop":[{"command":"keep"}]}, "foo":true});
        fs::write(&antigravity, flat.to_string()).unwrap();
        let yaml = "# 原有规则\r\n- set:\r\n    enabled: !!js process.env.DSH # comment\r\n";
        fs::write(&patch, yaml).unwrap();
        assert_eq!(list(&config, &home)[0].status, "outdated");

        let statuses = change(&config, &home, "all", true).unwrap();
        assert!(
            statuses.iter().all(|h| h.status == "installed"),
            "{statuses:?}"
        );
        let files = [&codex, &claude, &antigravity, &pi, &plugin, &patch, &helper];
        let snapshot = || files.map(|path| fs::read_to_string(path).unwrap());
        let first = snapshot();
        assert!(first[1].starts_with('\u{feff}') && first[1].ends_with("\r\n"));
        assert!(first[5].starts_with(yaml));
        assert!(first[6].starts_with("// @chat-hook-notify v1\n"));
        for source in [&first[3], &first[4]] {
            assert!(source.starts_with("// @chat-notify-managed v1\n"));
            assert!(
                source.contains(&serde_json::to_string(&config.join("local-mcp.json")).unwrap())
            );
        }
        assert_eq!(change(&config, &home, "all", true).unwrap(), statuses);
        assert_eq!(snapshot(), first);
        let codex_json = load_json(&codex);
        assert_eq!(codex_json["hooks"]["Stop"][0], other["hooks"]["Stop"][0]);
        assert_eq!(
            codex_json["hooks"]["Stop"][1],
            json!({
                "matcher":"","hooks":[{"type":"command","command":format!("node \"{}\" --harness Codex --kind done",helper.display())}]
            })
        );
        let claude_json = load_json(&claude);
        for (event, index, kind) in [("Stop", 1, "done"), ("PermissionRequest", 0, "approval")] {
            assert_eq!(
                claude_json["hooks"][event][index],
                json!({
                    "matcher":"", "hooks":[{"type":"command", "timeout":10,
                        "command":format!("node \"{}\" --harness \"Claude Code\" --kind {kind}",helper.display())}]
                })
            );
        }
        assert_eq!(
            load_json(&antigravity)["chat-notify"],
            json!({"Stop":[{"type":"command","timeout":10,
                "command":format!("node \"{}\" --harness Antigravity --kind done --antigravity",helper.display())
            }]})
        );
        assert!(!home.join(".codex/config.toml").exists());
        assert!(!home.join(".dsh/package.json").exists());
        assert!(!home.join(".dsh/profiles").exists());

        fs::write(&helper, "// @chat-hook-notify v0\n").unwrap();
        fs::write(&pi, "// @chat-notify-managed v0\n").unwrap();
        fs::write(&plugin, "// @chat-notify-managed v0\n").unwrap();
        assert!(list(&config, &home).iter().all(|h| h.status == "outdated"));
        change(&config, &home, "all", true).unwrap();
        assert_eq!(snapshot(), first);
        let mut partial = claude_json;
        partial["hooks"]
            .as_object_mut()
            .unwrap()
            .remove("PermissionRequest");
        fs::write(&claude, partial.to_string()).unwrap();
        fs::remove_file(&plugin).unwrap();
        fs::remove_file(&helper).unwrap();
        let statuses = list(&config, &home);
        assert_eq!(statuses[0].status, "outdated");
        assert_eq!(statuses[4].status, "outdated");
        change(&config, &home, "codex", true).unwrap();
        assert_eq!(list(&config, &home)[1].status, "outdated");

        let removed = change(&config, &home, "all", false).unwrap();
        assert!(removed.iter().all(|h| h.status == "not_installed"));
        assert_eq!(load_json(&codex), other);
        assert_eq!(load_json(&claude), other);
        assert_eq!(load_json(&antigravity), flat);
        assert_eq!(fs::read_to_string(patch).unwrap(), yaml);
        assert!(!pi.exists() && !plugin.exists());
        assert_eq!(change(&config, &home, "all", false).unwrap(), removed);
    }

    #[test]
    fn invalid_files_and_unmanaged_plugins_are_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let config = dir.path().join("config");
        for h in &HARNESSES[..3] {
            let path = home.join(h.file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "{bad").unwrap();
            for install in [true, false] {
                let error = change(&config, &home, h.id, install).unwrap_err();
                assert!(error.contains("JSON"));
                assert_eq!(fs::read_to_string(&path).unwrap(), "{bad");
            }
            fs::remove_file(&path).unwrap();
        }
        let patch = home.join(".dsh/cordis.patch.yml");
        fs::create_dir_all(patch.parent().unwrap()).unwrap();
        for invalid in [
            "key: value\n",
            "# >>> chat-notify-managed v1 >>>\n- insert:\n",
            YAML_END,
            "- set:\n# <<< chat-notify-managed",
            "[]\n- item\n",
        ] {
            fs::write(&patch, invalid).unwrap();
            for install in [true, false] {
                assert!(change(&config, &home, "deepseek", install).is_err());
                assert_eq!(fs::read_to_string(&patch).unwrap(), invalid);
            }
            let statuses = change(&config, &home, "all", true).unwrap();
            assert_eq!(statuses[4].status, "error");
            assert_eq!(fs::read_to_string(&patch).unwrap(), invalid);
            assert!(!home.join(".dsh/chat-notify.mjs").exists());
        }
        fs::write(&patch, YAML_BLOCK).unwrap();
        for (id, file) in [
            ("pi", ".pi/agent/extensions/chat-notify.ts"),
            ("deepseek", ".dsh/chat-notify.mjs"),
        ] {
            let path = home.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "// user script").unwrap();
            for install in [true, false] {
                assert!(change(&config, &home, id, install)
                    .unwrap_err()
                    .contains("托管"));
                assert_eq!(fs::read_to_string(&path).unwrap(), "// user script");
                assert_eq!(fs::read_to_string(&patch).unwrap(), YAML_BLOCK);
            }
        }
    }

    #[test]
    fn batch_changes_skip_configuration_errors_and_recover_after_repairs() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let config = dir.path().join("config");
        for harness in HARNESSES {
            fs::create_dir_all(home.join(harness.file).parent().unwrap()).unwrap();
        }
        let bad_json = home.join(".claude/settings.json");
        let pi = home.join(".pi/agent/extensions/chat-notify.ts");
        let patch = home.join(".dsh/cordis.patch.yml");
        let plugin = home.join(".dsh/chat-notify.mjs");
        fs::write(&bad_json, "{broken").unwrap();
        fs::write(&pi, "// user Pi").unwrap();
        fs::write(&patch, YAML_BLOCK).unwrap();
        fs::write(&plugin, "// user DeepSeek").unwrap();
        let check = |statuses: &[HarnessHookStatus], healthy: &str| {
            assert_eq!(statuses[0].status, healthy);
            assert_eq!(statuses[2].status, healthy);
            for (index, detail) in [(1, "JSON"), (3, "托管"), (4, "托管")] {
                assert_eq!(statuses[index].status, "error");
                assert!(statuses[index].note.as_ref().unwrap().contains(detail));
            }
            assert_eq!(fs::read_to_string(&bad_json).unwrap(), "{broken");
            assert_eq!(fs::read_to_string(&pi).unwrap(), "// user Pi");
            assert_eq!(fs::read_to_string(&patch).unwrap(), YAML_BLOCK);
            assert_eq!(fs::read_to_string(&plugin).unwrap(), "// user DeepSeek");
        };
        check(&list(&config, &home), "not_installed");
        check(&change(&config, &home, "all", true).unwrap(), "installed");
        check(
            &change(&config, &home, "all", false).unwrap(),
            "not_installed",
        );
        for install in [true, false] {
            assert!(change(&config, &home, "claude", install)
                .unwrap_err()
                .contains("JSON"));
            assert!(change(&config, &home, "deepseek", install)
                .unwrap_err()
                .contains("托管"));
        }
        fs::write(&bad_json, "{}").unwrap();
        fs::remove_file(&pi).unwrap();
        fs::remove_file(&plugin).unwrap();
        assert_eq!(list(&config, &home)[4].status, "outdated");
        assert!(change(&config, &home, "all", true)
            .unwrap()
            .iter()
            .all(|h| h.status == "installed"));
    }

    #[test]
    fn command_paths_obey_platform_specific_quoting() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().to_string_lossy().replace('\\', "/");
        let normal = format!("{base}/Chat Settings/{HELPER}");
        let backslashes = format!(r"{base}/Chat\\Settings/{HELPER}");
        let variable = format!("{base}/%APPDATA%/{HELPER}");
        assert!(safe_command_path(&normal, false));
        assert!(!safe_command_path(&backslashes, false));
        assert!(safe_command_path(&backslashes, true));
        assert!(!safe_command_path(&variable, true));
        for unsafe_path in ["a\"b", "a\nb", "a\rb", "$var"] {
            assert!(!safe_command_path(unsafe_path, false));
            assert!(!safe_command_path(unsafe_path, true));
        }
    }

    #[test]
    fn removing_the_last_group_preserves_the_codex_hooks_container() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let config = dir.path().join("config");
        for (id, file, expected) in [
            ("codex", ".codex/hooks.json", json!({"hooks":{}})),
            ("claude", ".claude/settings.json", json!({})),
        ] {
            change(&config, &home, id, true).unwrap();
            change(&config, &home, id, false).unwrap();
            assert_eq!(load_json(&home.join(file)), expected);
        }
    }

    #[test]
    fn yaml_preserves_comments_and_replaces_only_the_managed_range() {
        for initial in ["", "[]\n", "   \n"] {
            let (_, installed) = yaml_patch(initial, true).unwrap();
            assert_eq!(installed.as_deref(), Some(YAML_BLOCK));
            assert_eq!(
                yaml_patch(&installed.unwrap(), false).unwrap(),
                (true, None)
            );
        }
        let comments = "# top\n[] # inline\n# end\n";
        let (_, installed) = yaml_patch(comments, true).unwrap();
        let (_, removed) = yaml_patch(&installed.unwrap(), false).unwrap();
        let removed = removed.unwrap();
        assert_eq!(removed, "# top\n # inline\n# end\n[]\n");
        let (_, reinstalled) = yaml_patch(&removed, true).unwrap();
        assert_eq!(
            yaml_patch(&reinstalled.unwrap(), false).unwrap().1.unwrap(),
            removed
        );
        let original = format!("- first\n{}- last\n", YAML_BLOCK.replace("v1", "v0"));
        let (_, updated) = yaml_patch(&original, true).unwrap();
        let updated = updated.unwrap();
        assert_eq!(updated, format!("- first\n{YAML_BLOCK}- last\n"));
        assert_eq!(
            yaml_patch(&updated, false).unwrap().1.unwrap(),
            "- first\n- last\n"
        );
    }

    #[test]
    fn concurrent_change_rolls_back_previous_edits() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("one");
        let second = dir.path().join("two");
        fs::write(&first, "before").unwrap();
        fs::write(&second, "concurrent change").unwrap();
        let changes = [
            Edit {
                path: first.clone(),
                before: Some("before".into()),
                after: Some("after".into()),
            },
            Edit {
                path: second.clone(),
                before: None,
                after: Some("after".into()),
            },
        ];
        assert!(commit(&changes).is_err());
        assert_eq!(fs::read_to_string(first).unwrap(), "before");
        assert_eq!(fs::read_to_string(second).unwrap(), "concurrent change");
    }

    #[test]
    fn antigravity_merge_json_preserves_unmanaged_user_chat_notify_and_replaces_managed() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let config = dir.path().join("config");
        let antigravity_harness = HARNESSES.iter().find(|h| h.id == "antigravity").unwrap();
        let helper = config.join(HELPER);
        let hooks_path = home.join(antigravity_harness.file);
        fs::create_dir_all(hooks_path.parent().unwrap()).unwrap();
        fs::create_dir_all(home.join(".gemini/antigravity")).unwrap();

        // 1. User-owned "chat-notify" entry with custom command
        let user_owned = json!({
            "chat-notify": {
                "Stop": [{"type": "command", "command": "/usr/local/bin/my-notify --done"}]
            },
            "other-hook": {
                "Stop": [{"type": "command", "command": "keep-me"}]
            }
        });
        let raw_user_owned = serde_json::to_string_pretty(&user_owned).unwrap();
        fs::write(&hooks_path, &raw_user_owned).unwrap();

        // Direct merge_json install must fail and leave root unmodified
        let mut root = user_owned.clone();
        let err = merge_json(&mut root, antigravity_harness, &helper, true).unwrap_err();
        assert!(err.contains("chat-notify") && err.contains("托管"), "{err}");
        assert_eq!(root, user_owned);

        // Direct merge_json uninstall must return Ok(false) and leave root unmodified
        let mut root_uninstall = user_owned.clone();
        let managed = merge_json(&mut root_uninstall, antigravity_harness, &helper, false).unwrap();
        assert!(!managed);
        assert_eq!(root_uninstall, user_owned);

        // change() install/uninstall & list() preserve hooks.json on disk
        let install_err = change(&config, &home, "antigravity", true).unwrap_err();
        assert!(install_err.contains("托管"), "{install_err}");
        assert_eq!(fs::read_to_string(&hooks_path).unwrap(), raw_user_owned);
        let statuses = change(&config, &home, "antigravity", false).unwrap();
        assert_eq!(statuses[2].status, "error");
        assert_eq!(fs::read_to_string(&hooks_path).unwrap(), raw_user_owned);

        // Non-object or empty "chat-notify" is also treated as unmanaged and preserved
        for non_managed in [json!("custom"), json!([]), json!({"Stop": []})] {
            let mut v = json!({"chat-notify": non_managed});
            let before = v.clone();
            assert!(merge_json(&mut v, antigravity_harness, &helper, true).is_err());
            assert_eq!(v, before);
            assert!(!merge_json(&mut v, antigravity_harness, &helper, false).unwrap());
            assert_eq!(v, before);
        }

        // 2. Chat-managed "chat-notify" is replaced on install and removed on uninstall
        let managed_old = json!({
            "chat-notify": {
                "Stop": [{"type": "command", "command": "node \"/old/chat-hook-notify.mjs\" --old"}]
            },
            "other-hook": {
                "Stop": [{"type": "command", "command": "keep-me"}]
            }
        });
        fs::write(&hooks_path, serde_json::to_string_pretty(&managed_old).unwrap()).unwrap();
        let upgraded = change(&config, &home, "antigravity", true).unwrap();
        assert_eq!(upgraded[2].status, "installed");
        let after_install = load_json(&hooks_path);
        assert!(is_managed_antigravity_entry(&after_install["chat-notify"]));
        assert_eq!(after_install["other-hook"], managed_old["other-hook"]);

        let removed = change(&config, &home, "antigravity", false).unwrap();
        assert_eq!(removed[2].status, "not_installed");
        let after_remove = load_json(&hooks_path);
        assert!(after_remove.get("chat-notify").is_none());
        assert_eq!(after_remove["other-hook"], managed_old["other-hook"]);
    }
}
