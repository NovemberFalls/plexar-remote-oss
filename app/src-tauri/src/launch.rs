//! Opens another AI tool (Claude Code, Codex or Plexar Studio) on one computer, with the Plexar tools ready.

use plexar_remote::exec::{CREATE_NO_WINDOW, system32};
use plexar_remote::fleet;
use serde_json::{Value, json};
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

type Reply<T> = Result<T, String>;

/// The bundled MCP script and the agent program, as `main.rs` `state` reports them to the AI tools page.
pub fn mcp_paths() -> Reply<(PathBuf, PathBuf)> {
    let dir = std::env::current_exe().map_err(|e| e.to_string())?;
    Ok((dir.with_file_name("mcp.mjs"), dir.with_file_name("plexar-remote.exe")))
}

/// The names the app shows are letters, digits, spaces and a few marks. Anything else could confuse a terminal.
fn check_target(target: &str) -> Reply<()> {
    let fine = |c: char| c.is_alphanumeric() || " -_.()'".contains(c);
    if target.is_empty() || target.chars().count() > 60 || !target.chars().all(fine) {
        return Err("That computer's name has characters this feature cannot pass on safely.".into());
    }
    Ok(())
}

fn prompt(target: &str) -> String {
    format!(
        "Help diagnose the computer {target} with the plexar-remote tools. Ask before running commands or closing programs."
    )
}

/// The MCP settings that point an AI tool at the bundled server, aimed at one computer.
fn mcp_config(script: &str, program: &str, target: &str) -> Value {
    json!({ "mcpServers": { "plexar-remote": {
        "command": "node", "args": [script, program], "env": { "PLEXAR_TARGET": target } } } })
}

/// Codex takes its MCP server as `-c key=value` pairs, where each value is TOML (a JSON string is a valid TOML string).
fn codex_args(script: &str, program: &str, target: &str) -> Vec<String> {
    let s = |v: &str| Value::String(v.into()).to_string();
    let key = "mcp_servers.plexar-remote";
    vec![
        "codex".into(),
        "-c".into(),
        format!("{key}.command=\"node\""),
        "-c".into(),
        format!("{key}.args=[{},{}]", s(script), s(program)),
        "-c".into(),
        format!("{key}.env.PLEXAR_TARGET={}", s(target)),
        prompt(target),
    ]
}

fn claude_args(config: &str, target: &str) -> Vec<String> {
    // The option takes every word after it, so the request comes first.
    vec!["claude".into(), prompt(target), "--mcp-config".into(), config.into()]
}

/// Where `program` is on PATH, never in the current folder: a program, or the `.cmd` shim npm installs.
fn find(program: &str) -> Option<PathBuf> {
    let mut find = Command::new(system32("where.exe").ok()?);
    find.arg(format!("$PATH:{program}")).stdin(Stdio::null()).stderr(Stdio::null());
    let out = find.creation_flags(CREATE_NO_WINDOW).output().ok()?;
    let found = String::from_utf8_lossy(&out.stdout).lines().map(str::trim).map(str::to_string).find(|l| {
        let l = l.to_lowercase();
        l.ends_with(".exe") || l.ends_with(".cmd")
    });
    found.filter(|_| out.status.success()).map(PathBuf::from)
}

/// Runs the tool in a console window of its own. The arguments go as a list, never as a shell string: for a `.cmd`
/// shim Rust escapes them for cmd itself, and refuses any it cannot pass on safely.
fn in_terminal(program: &Path, args: &[String]) -> Reply<()> {
    const CREATE_NEW_CONSOLE: u32 = 0x10;
    let mut tool = Command::new(program);
    tool.args(&args[1..]).creation_flags(CREATE_NEW_CONSOLE);
    tool.spawn().map(drop).map_err(|e| format!("Could not open a terminal: {e}"))
}

fn put_on_clipboard(text: &str) -> Reply<()> {
    let script = "[Console]::InputEncoding=[Text.Encoding]::UTF8; [Console]::In.ReadToEnd() | Set-Clipboard";
    let powershell = system32(r"WindowsPowerShell\v1.0\powershell.exe").map_err(|e| e.to_string())?;
    let mut child = Command::new(powershell)
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .stdin(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| e.to_string())?;
    child.stdin.take().ok_or("no stdin")?.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    child.wait().map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn launch_agent(_app: tauri::AppHandle, tool: String, target: String) -> Result<String, String> {
    check_target(&target)?;
    let (script, program) = mcp_paths()?;
    let (script, program) = (script.to_string_lossy().into_owned(), program.to_string_lossy().into_owned());
    let config = mcp_config(&script, &program, &target);
    match tool.as_str() {
        "claude" => {
            let exe = find("claude")
                .ok_or("Claude Code is not installed. Install it from https://claude.com/claude-code first.")?;
            let file = std::env::temp_dir()
                .join(format!("plexar-remote-{}.json", fleet::random_key().map_err(|e| e.to_string())?));
            std::fs::write(&file, config.to_string()).map_err(|e| e.to_string())?;
            in_terminal(&exe, &claude_args(&file.to_string_lossy(), &target))?;
            Ok("Claude Code is opening in a new window.".into())
        }
        "codex" => {
            let exe = find("codex").ok_or("Codex is not installed. Install it with: npm install -g @openai/codex")?;
            in_terminal(&exe, &codex_args(&script, &program, &target))?;
            Ok("Codex is opening in a new window.".into())
        }
        "studio" => {
            let exe = std::env::var_os("LOCALAPPDATA")
                .map(|d| PathBuf::from(d).join("Plexar-Studio").join("plexar-studio.exe"));
            let exe = exe.filter(|e| e.exists()).ok_or("Plexar Studio is not installed on this computer.")?;
            Command::new(exe).spawn().map_err(|e| format!("Could not start Plexar Studio: {e}"))?;
            let pretty = serde_json::to_string_pretty(&config).map_err(|e| e.to_string())?;
            put_on_clipboard(&format!("{}\n\nAdd this to your MCP settings:\n{pretty}", prompt(&target)))?;
            Ok("Plexar Studio is starting. Paste (Ctrl+V) into it: the request and the tool settings are on your clipboard.".into())
        }
        _ => Err("Unknown tool.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ui_names_pass() {
        for ok in ["test-pc", "Ada's laptop (2)", "pc_1.local"] {
            assert!(check_target(ok).is_ok(), "{ok}");
        }
        for bad in ["", "a&b", "a\"b", "a|b", "a%b", "a\nb", "a^b", "a;b", "a\\b"] {
            assert!(check_target(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn codex_gets_the_server_as_config_pairs() {
        let a = codex_args("C:\\app\\mcp.mjs", "C:\\app\\plexar-remote.exe", "Ada's PC");
        assert_eq!(a[2], "mcp_servers.plexar-remote.command=\"node\"");
        assert_eq!(a[4], r#"mcp_servers.plexar-remote.args=["C:\\app\\mcp.mjs","C:\\app\\plexar-remote.exe"]"#);
        assert_eq!(a[6], "mcp_servers.plexar-remote.env.PLEXAR_TARGET=\"Ada's PC\"");
        assert!(a[7].contains("Ada's PC"));
        assert_eq!(claude_args("f.json", "x")[2..], ["--mcp-config", "f.json"]);
    }
}
