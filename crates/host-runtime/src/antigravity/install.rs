//! Controlled install, inspect, update, and uninstall for the Chat Antigravity Sidecar.
//!
//! Strictly operates ONLY inside `<home_dir>/.gemini/config/sidecars/chat-personal-agent/`.
//! Never reads or modifies `~/.gemini/config/config.json`, other sidecars, or user-owned files.

use super::{
    AntigravitySidecarStatus, SidecarRuntimeSnapshot, SIDECAR_DISPLAY_NAME, SIDECAR_ID,
    SIDECAR_SCRIPT_NAME,
};
use serde_json::{json, Value};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;

const MANAGED_HEADER: &str = "// @chat-sidecar-managed";
const SIDECAR_JSON_NAME: &str = "sidecar.json";
const DEFAULT_NOTE: &str = "安装后请在 Antigravity 桌面 App 的 Automations 页面手动启用「Chat Personal Agent」Sidecar；当前仅支持接续桌面已有会话，暂不支持指定已有项目新建会话。";

struct Edit {
    path: PathBuf,
    before: Option<String>,
    after: Option<String>,
}

struct Plan {
    managed: bool,
    edits: Vec<Edit>,
}

fn read_opt(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("读取 {} 失败：{e}", path.display())),
    }
}

fn write_atomic(path: &Path, content: Option<&str>) -> io::Result<()> {
    let Some(content) = content else {
        match fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        }
    };
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing parent dir"))?;
    fs::create_dir_all(parent)?;
    let tmp_path = parent.join(format!(".chat-sidecar-tmp-{}", Uuid::new_v4().simple()));
    let write_res = (|| -> io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
}

fn commit(edits: &[Edit]) -> Result<(), String> {
    for (idx, edit) in edits.iter().enumerate() {
        let res = read_opt(&edit.path).and_then(|cur| {
            if cur != edit.before {
                return Err(format!("{} 已被其他程序修改，请重试", edit.path.display()));
            }
            write_atomic(&edit.path, edit.after.as_deref())
                .map_err(|e| format!("写入 {} 失败：{e}", edit.path.display()))
        });
        if let Err(mut msg) = res {
            for prev in edits[..idx].iter().rev() {
                if read_opt(&prev.path).as_ref() != Ok(&prev.after)
                    || write_atomic(&prev.path, prev.before.as_deref()).is_err()
                {
                    msg.push_str(&format!("，且无法还原 {}", prev.path.display()));
                }
            }
            return Err(msg);
        }
    }
    Ok(())
}

pub fn sidecar_dir(home_dir: &Path) -> PathBuf {
    home_dir
        .join(".gemini")
        .join("config")
        .join("sidecars")
        .join(SIDECAR_ID)
}

pub fn antigravity_detected(home_dir: &Path) -> bool {
    home_dir.join(".gemini").join("antigravity").is_dir()
        || home_dir.join(".gemini").join("config").is_dir()
}

fn expected_sidecar_json() -> String {
    let doc = json!({
        "display_name": SIDECAR_DISPLAY_NAME,
        "command": "node",
        "args": [SIDECAR_SCRIPT_NAME],
        "restart_policy": "on-failure",
    });
    let mut s = serde_json::to_string_pretty(&doc).expect("valid static sidecar.json");
    s.push('\n');
    s
}

fn expected_sidecar_script(bridge_config_path: &Path) -> Result<String, String> {
    let path_str = bridge_config_path
        .to_str()
        .ok_or_else(|| "Sidecar 桥接配置路径需要有效的 UTF-8 编码".to_string())?;
    let encoded = serde_json::to_string(path_str).map_err(|e| e.to_string())?;
    let rendered = include_str!("sidecar.mjs")
        .replace("__CHAT_BRIDGE_CONFIG__", &encoded)
        .replace("\r\n", "\n");
    Ok(rendered)
}

fn is_managed_sidecar_json(raw: &str) -> Result<bool, String> {
    let stripped = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let val: Value = serde_json::from_str(stripped)
        .map_err(|e| format!("sidecar.json 不是有效的 JSON，已保留原文件：{e}"))?;
    let Some(obj) = val.as_object() else {
        return Err("sidecar.json 顶层必须是 JSON 对象，已保留原文件".into());
    };
    let cmd_ok = obj.get("command").and_then(Value::as_str) == Some("node");
    let args_ok = obj
        .get("args")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.len() == 1 && arr[0].as_str() == Some(SIDECAR_SCRIPT_NAME)
        });
    Ok(cmd_ok && args_ok)
}

fn build_plan(
    bridge_config_path: &Path,
    home_dir: &Path,
    install: bool,
) -> Result<Plan, String> {
    let dir = sidecar_dir(home_dir);
    let cfg_path = dir.join(SIDECAR_JSON_NAME);
    let script_path = dir.join(SIDECAR_SCRIPT_NAME);

    let cfg_before = read_opt(&cfg_path)?;
    let script_before = read_opt(&script_path)?;

    let mut managed = false;
    if let Some(ref raw) = cfg_before {
        if !is_managed_sidecar_json(raw)? {
            return Err(format!(
                "{} 不是 Chat 托管的 Sidecar 配置，已保留原文件",
                cfg_path.display()
            ));
        }
        managed = true;
    }
    if let Some(ref raw) = script_before {
        if !raw.starts_with(MANAGED_HEADER) {
            return Err(format!(
                "{} 不是 Chat 托管的 Sidecar 脚本，已保留原文件",
                script_path.display()
            ));
        }
        managed = true;
    }

    let mut edits = Vec::new();
    if install {
        let script_after = expected_sidecar_script(bridge_config_path)?;
        let cfg_after = expected_sidecar_json();
        // Write script first, then sidecar.json so Antigravity never observes sidecar.json without script.
        if script_before.as_deref() != Some(script_after.as_str()) {
            edits.push(Edit {
                path: script_path,
                before: script_before,
                after: Some(script_after),
            });
        }
        if cfg_before.as_deref() != Some(cfg_after.as_str()) {
            edits.push(Edit {
                path: cfg_path,
                before: cfg_before,
                after: Some(cfg_after),
            });
        }
    } else if managed {
        // Remove sidecar.json first, then script.
        if cfg_before.is_some() {
            edits.push(Edit {
                path: cfg_path,
                before: cfg_before,
                after: None,
            });
        }
        if script_before.is_some() {
            edits.push(Edit {
                path: script_path,
                before: script_before,
                after: None,
            });
        }
    }

    Ok(Plan { managed, edits })
}

pub fn inspect_sidecar(
    bridge_config_path: &Path,
    home_dir: &Path,
    runtime: SidecarRuntimeSnapshot,
    harness_enabled: Option<bool>,
) -> AntigravitySidecarStatus {
    let dir = sidecar_dir(home_dir);
    let cfg_path = dir.join(SIDECAR_JSON_NAME);
    let script_path = dir.join(SIDECAR_SCRIPT_NAME);

    let (install_status, note) = match build_plan(bridge_config_path, home_dir, true) {
        Ok(p) if !p.managed => ("not_installed".to_string(), DEFAULT_NOTE.to_string()),
        Ok(p) if p.edits.is_empty() => ("installed".to_string(), DEFAULT_NOTE.to_string()),
        Ok(_) => (
            "outdated".to_string(),
            "已检测到旧版或不完整的 Chat Antigravity Sidecar 文件，请点击更新。".to_string(),
        ),
        Err(msg) => ("error".to_string(), msg),
    };

    let supports_continue =
        install_status == "installed" && runtime.connected && runtime.agentapi_available;

    AntigravitySidecarStatus {
        sidecar_id: SIDECAR_ID.to_string(),
        display_name: SIDECAR_DISPLAY_NAME.to_string(),
        detected: antigravity_detected(home_dir),
        install_status,
        sidecar_dir: dir.display().to_string(),
        config_path: cfg_path.display().to_string(),
        script_path: script_path.display().to_string(),
        harness_enabled,
        bridge_running: runtime.bridge_running,
        connected: runtime.connected,
        last_seen_at: runtime.last_seen_at,
        sidecar_version: runtime.sidecar_version,
        agentapi_available: runtime.agentapi_available,
        agentapi_mode: runtime.agentapi_mode,
        agentapi_error: runtime.agentapi_error,
        supports_continue,
        supports_create_in_existing_project: false,
        note,
    }
}

pub fn install_sidecar(
    bridge_config_path: &Path,
    home_dir: &Path,
    runtime: SidecarRuntimeSnapshot,
    harness_enabled: Option<bool>,
) -> Result<AntigravitySidecarStatus, String> {
    let plan = build_plan(bridge_config_path, home_dir, true)?;
    commit(&plan.edits)?;
    Ok(inspect_sidecar(
        bridge_config_path,
        home_dir,
        runtime,
        harness_enabled,
    ))
}

pub fn uninstall_sidecar(
    bridge_config_path: &Path,
    home_dir: &Path,
    runtime: SidecarRuntimeSnapshot,
    harness_enabled: Option<bool>,
) -> Result<AntigravitySidecarStatus, String> {
    let plan = build_plan(bridge_config_path, home_dir, false)?;
    commit(&plan.edits)?;
    // Remove our own sidecar directory ONLY if it is now completely empty.
    let dir = sidecar_dir(home_dir);
    let _ = fs::remove_dir(&dir);
    Ok(inspect_sidecar(
        bridge_config_path,
        home_dir,
        runtime,
        harness_enabled,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn install_update_uninstall_and_protect_foreign_files_without_touching_config_json() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("home");
        let bridge_cfg = dir.path().join("host-data").join("antigravity-sidecar-bridge.json");
        fs::create_dir_all(home.join(".gemini/config")).unwrap();
        let global_cfg = home.join(".gemini/config/config.json");
        fs::write(&global_cfg, r#"{"user":"keep"}"#).unwrap();

        let st0 = inspect_sidecar(&bridge_cfg, &home, SidecarRuntimeSnapshot::default(), Some(false));
        assert!(st0.detected);
        assert_eq!(st0.install_status, "not_installed");
        assert!(!st0.supports_create_in_existing_project);

        let st1 = install_sidecar(&bridge_cfg, &home, SidecarRuntimeSnapshot::default(), Some(true)).unwrap();
        assert_eq!(st1.install_status, "installed");
        assert_eq!(fs::read_to_string(&global_cfg).unwrap(), r#"{"user":"keep"}"#);

        let sc_json: Value = serde_json::from_str(&fs::read_to_string(&st1.config_path).unwrap()).unwrap();
        assert_eq!(
            sc_json,
            json!({
                "display_name": "Chat Personal Agent",
                "command": "node",
                "args": ["chat-sidecar.mjs"],
                "restart_policy": "on-failure"
            })
        );
        let script_text = fs::read_to_string(&st1.script_path).unwrap();
        assert!(script_text.starts_with("// @chat-sidecar-managed v1\n"));
        assert!(script_text.contains("antigravity-sidecar-bridge.json"));

        // Older managed script triggers outdated -> update restores exact version.
        fs::write(&st1.script_path, "// @chat-sidecar-managed v0\n").unwrap();
        let st_old = inspect_sidecar(&bridge_cfg, &home, SidecarRuntimeSnapshot::default(), Some(true));
        assert_eq!(st_old.install_status, "outdated");
        let st_upd = install_sidecar(&bridge_cfg, &home, SidecarRuntimeSnapshot::default(), Some(true)).unwrap();
        assert_eq!(st_upd.install_status, "installed");

        // Uninstall removes only managed files and preserves any extra user file in the folder.
        let user_note = sidecar_dir(&home).join("user-note.txt");
        fs::write(&user_note, "keep me").unwrap();
        let st_rm = uninstall_sidecar(&bridge_cfg, &home, SidecarRuntimeSnapshot::default(), Some(false)).unwrap();
        assert_eq!(st_rm.install_status, "not_installed");
        assert!(!Path::new(&st_rm.config_path).exists());
        assert!(!Path::new(&st_rm.script_path).exists());
        assert_eq!(fs::read_to_string(&user_note).unwrap(), "keep me");
        assert_eq!(fs::read_to_string(&global_cfg).unwrap(), r#"{"user":"keep"}"#);

        // Foreign sidecar.json or script is protected and never overwritten or removed.
        fs::write(&st_rm.config_path, r#"{"command":"python","args":["custom.py"]}"#).unwrap();
        let err = install_sidecar(&bridge_cfg, &home, SidecarRuntimeSnapshot::default(), Some(true)).unwrap_err();
        assert!(err.contains("托管"), "{err}");
        assert!(uninstall_sidecar(&bridge_cfg, &home, SidecarRuntimeSnapshot::default(), Some(true)).is_err());
        assert_eq!(
            fs::read_to_string(&st_rm.config_path).unwrap(),
            r#"{"command":"python","args":["custom.py"]}"#
        );
    }
}
