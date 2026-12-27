//! Semantic accessibility layer for custom-drawn UI.
//!
//! Every control is described as a role/name/value/state node so screen
//! readers can announce focus changes and the tree can be inspected/copied.
//! Announcements use `spd-say` by default (or `VESPER_SCREEN_READER_CMD`,
//! which receives the text as a final argument or replaces `{}`).

use crate::util::split_command_args;
use std::process::{Command, Stdio};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    Window,
    Dialog,
    TabList,
    Tab,
    Terminal,
    Menu,
    MenuItem,
    Button,
    TextField,
    List,
    ListItem,
    Toggle,
    Slider,
    ComboBox,
    Status,
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Role::Window => "window",
            Role::Dialog => "dialog",
            Role::TabList => "tab list",
            Role::Tab => "tab",
            Role::Terminal => "terminal",
            Role::Menu => "menu",
            Role::MenuItem => "menu item",
            Role::Button => "button",
            Role::TextField => "text field",
            Role::List => "list",
            Role::ListItem => "list item",
            Role::Toggle => "toggle",
            Role::Slider => "slider",
            Role::ComboBox => "combo box",
            Role::Status => "status",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Node {
    pub depth: usize,
    pub role: Role,
    pub name: String,
    pub description: String,
    pub value: Option<String>,
    pub focused: bool,
    pub selected: bool,
}

impl Node {
    pub fn spoken(&self) -> String {
        let mut s = format!("{}: {}", self.role.name(), self.name);
        if let Some(v) = &self.value {
            if !v.is_empty() {
                s.push_str(", ");
                s.push_str(v);
            }
        }
        if !self.description.is_empty() {
            s.push_str(". ");
            s.push_str(&self.description);
        }
        s
    }

    fn to_line(&self) -> String {
        let mut s = format!("{}- [{}] {}", "  ".repeat(self.depth), self.role.name(), self.name);
        if let Some(v) = &self.value {
            if !v.is_empty() {
                s.push_str(&format!(" = {}", v));
            }
        }
        if self.selected {
            s.push_str(" (selected)");
        }
        if self.focused {
            s.push_str(" (focused)");
        }
        if !self.description.is_empty() {
            s.push_str(&format!(" — {}", self.description));
        }
        s
    }
}

#[derive(Default)]
pub struct Tree {
    pub nodes: Vec<Node>,
}

impl Tree {
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn push(
        &mut self,
        depth: usize,
        role: Role,
        name: impl Into<String>,
        value: Option<&str>,
        description: impl Into<String>,
        focused: bool,
        selected: bool,
    ) {
        self.nodes.push(Node {
            depth,
            role,
            name: name.into(),
            value: value.map(str::to_string),
            description: description.into(),
            focused,
            selected,
        });
    }

    pub fn focused(&self) -> Option<&Node> {
        self.nodes.iter().find(|n| n.focused)
    }

    pub fn spoken_focus(&self) -> String {
        self.focused().map(Node::spoken).unwrap_or_default()
    }

    pub fn to_text(&self) -> String {
        self.nodes.iter().map(Node::to_line).collect::<Vec<_>>().join("\n")
    }
}

/// Build the argument vector used to speak `text`. `custom` is the value of
/// `VESPER_SCREEN_READER_CMD`: tokens containing `{}` get the text substituted,
/// otherwise the text is appended as the last argument. Defaults to `spd-say`.
pub fn command_line_for(text: &str, custom: Option<&str>) -> Vec<String> {
    if let Some(cmd) = custom.map(str::trim).filter(|s| !s.is_empty()) {
        let parts = split_command_args(cmd);
        if !parts.is_empty() {
            if parts.iter().any(|p| p.contains("{}")) {
                return parts.into_iter().map(|p| p.replace("{}", text)).collect();
            }
            let mut parts = parts;
            parts.push(text.to_string());
            return parts;
        }
    }
    vec!["spd-say".to_string(), text.to_string()]
}

fn spawn_line(line: &[String]) -> bool {
    let Some((cmd, args)) = line.split_first() else { return false };
    let mut c = Command::new(cmd);
    c.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    c.spawn().is_ok()
}

/// Speak `text` asynchronously. Returns false when no speech command spawned.
pub fn announce(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() {
        return false;
    }
    let custom = std::env::var("VESPER_SCREEN_READER_CMD").ok();
    let line = command_line_for(text, custom.as_deref());
    if spawn_line(&line) {
        return true;
    }
    if custom.filter(|s| !s.trim().is_empty()).is_none() {
        for fallback in ["espeak-ng", "espeak"] {
            if spawn_line(&[fallback.to_string(), text.to_string()]) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_reports_roles_states_and_spoken_focus() {
        let mut t = Tree::new();
        t.push(0, Role::Window, "vesper", Some("tab 1"), "", false, false);
        t.push(1, Role::Dialog, "Preferences", None, "Appearance", false, false);
        t.push(2, Role::Toggle, "theme", Some("dark"), "cycle", true, true);
        let text = t.to_text();
        assert!(text.contains("[window] vesper = tab 1"));
        assert!(text.contains("  - [dialog] Preferences — Appearance"));
        assert!(text.contains("    - [toggle] theme = dark (selected) (focused) — cycle"));
        let focus = t.spoken_focus();
        assert_eq!(focus, "toggle: theme, dark. cycle");
    }

    #[test]
    fn spawn_line_reports_missing_and_existing_commands() {
        assert!(!spawn_line(&["vesper-definitely-missing-speech-cmd".to_string()]));
        assert!(spawn_line(&["sh".to_string(), "-c".to_string(), "exit 0".to_string()]));
    }

    #[test]
    fn announce_runs_configured_speech_command() {
        use std::time::Duration;
        let path = std::env::temp_dir().join(format!("vesper-a11y-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let cmd = format!("sh -c 'printf %s \"$1\" > {}' sh {{}}", path.display());
        std::env::set_var("VESPER_SCREEN_READER_CMD", &cmd);
        let ok = announce("hello accessibility");
        std::env::remove_var("VESPER_SCREEN_READER_CMD");
        assert!(ok);
        let mut content = String::new();
        for _ in 0..50 {
            content = std::fs::read_to_string(&path).unwrap_or_default();
            if !content.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = std::fs::remove_file(&path);
        assert_eq!(content, "hello accessibility");
    }

    #[test]
    fn command_line_substitutes_placeholder_or_appends_text() {
        assert_eq!(command_line_for("hello", None), vec!["spd-say", "hello"]);
        assert_eq!(
            command_line_for("hello", Some("say --voice {}")),
            vec!["say", "--voice", "hello"]
        );
        assert_eq!(
            command_line_for("hello", Some("my-speak -q")),
            vec!["my-speak", "-q", "hello"]
        );
        assert_eq!(command_line_for("hello", Some("   ")), vec!["spd-say", "hello"]);
    }
}
