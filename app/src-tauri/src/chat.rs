//! Chat mode: the window the person at a computer sees when someone is helping them.
//! The agent starts this as `Plexar Remote.exe chat <helper>` and talks to it in one JSON line per message:
//! the helper's words arrive on stdin as `{"from","text"}`, what the person types leaves on stdout as `{"text"}`.
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use tauri::{AppHandle, Emitter, WebviewUrl, WebviewWindowBuilder};

/// Longest message the helper's side accepts.
const MAX_CHARS: usize = 4000;

/// Sends what the person typed to the helper.
#[tauri::command]
fn chat_send(text: String) -> Result<(), String> {
    let text: String = text.trim().chars().take(MAX_CHARS).collect();
    let mut out = std::io::stdout().lock();
    writeln!(out, "{}", json!({ "text": text })).and_then(|()| out.flush()).map_err(|e| e.to_string())
}

/// Turns each line from the helper into an event for the page. When the pipe closes the helper has gone.
fn read_lines(app: AppHandle) {
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        if let Ok(m) = serde_json::from_str::<Value>(&line) {
            let _ = app.emit_to("chat", "chat", m);
        }
    }
    let _ = app.emit_to("chat", "chat_end", ());
}

/// Runs until the window is closed.
pub fn run(helper: String, context: tauri::Context) {
    let title = format!("Chat with {helper} - Plexar Remote");
    // The page reads the name from here, so it never has to parse it out of a URL.
    let name = format!("window.__HELPER__ = {};", Value::from(helper));
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![chat_send])
        .setup(move |app| {
            WebviewWindowBuilder::new(app, "chat", WebviewUrl::App("chat.html".into()))
                .title(title)
                .inner_size(420.0, 560.0)
                .always_on_top(true)
                .initialization_script(name.as_str())
                // Its own browser data: sharing the main app's fails while the main app runs with other settings.
                .data_directory(std::env::temp_dir().join("plexar-remote-chat"))
                .build()?;
            let handle = app.handle().clone();
            std::thread::spawn(move || read_lines(handle));
            Ok(())
        })
        .run(context)
        .expect("the chat window could not start");
}
