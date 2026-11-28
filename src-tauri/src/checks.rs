//! Machine-checkable postconditions for plan steps and the `wait_for` tool.
//!
//! Checks are evaluated locally from data the engine already has (active
//! window, Accessibility/OCR targets, file system), so they cost no model call.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

const MAX_CHECK_VALUE_CHARS: usize = 200;

/// Every check kind the planner and actor may use.
pub const CHECK_KINDS: &[&str] = &[
    "none",
    "app_focused",
    "window_title_contains",
    "screen_text_contains",
    "file_exists",
];

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum StepCheck {
    #[default]
    None,
    AppFocused(String),
    WindowTitleContains(String),
    ScreenTextContains(String),
    FileExists(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckOutcome {
    Passed,
    Failed,
    NotChecked,
}

/// What the engine can see when a check runs.
pub struct CheckObservation<'a> {
    pub app_name: &'a str,
    pub window_title: &'a str,
    /// Accessibility + OCR target lines from the screen capture.
    pub screen_lines: &'a [String],
}

impl StepCheck {
    /// Lenient constructor for model output: unknown kinds, empty values and
    /// unsafe paths become `None` instead of an error.
    pub fn from_parts(kind: &str, value: &str) -> StepCheck {
        let value: String = value
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_CHECK_VALUE_CHARS)
            .collect::<String>()
            .trim()
            .to_string();
        if value.is_empty() {
            return StepCheck::None;
        }
        match kind.trim().to_ascii_lowercase().as_str() {
            "app_focused" => StepCheck::AppFocused(value),
            "window_title_contains" => StepCheck::WindowTitleContains(value),
            "screen_text_contains" => StepCheck::ScreenTextContains(value),
            "file_exists" if expand_home_path(&value).is_some() => StepCheck::FileExists(value),
            _ => StepCheck::None,
        }
    }

    pub fn is_none(&self) -> bool {
        matches!(self, StepCheck::None)
    }

    /// Strong checks observe the result itself, not just which window is open,
    /// so a pass is trusted without asking a model.
    pub fn is_strong(&self) -> bool {
        matches!(self, StepCheck::ScreenTextContains(_) | StepCheck::FileExists(_))
    }

    pub fn needs_screen_capture(&self) -> bool {
        matches!(self, StepCheck::ScreenTextContains(_))
    }

    pub fn describe(&self) -> String {
        match self {
            StepCheck::None => "no check".to_string(),
            StepCheck::AppFocused(app) => format!("app \"{app}\" is focused"),
            StepCheck::WindowTitleContains(t) => format!("window title contains \"{t}\""),
            StepCheck::ScreenTextContains(t) => format!("screen shows \"{t}\""),
            StepCheck::FileExists(p) => format!("file exists at {p}"),
        }
    }
}

/// Expands `~/…` and accepts absolute paths inside the user's home folder only.
pub fn expand_home_path(raw: &str) -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let path = if let Some(rest) = raw.strip_prefix("~/") {
        home.join(rest)
    } else if raw.starts_with('/') {
        PathBuf::from(raw)
    } else {
        return None;
    };
    if path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return None;
    }
    path.starts_with(&home).then_some(path)
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

pub fn evaluate_check(check: &StepCheck, obs: &CheckObservation<'_>) -> CheckOutcome {
    let passed = match check {
        StepCheck::None => return CheckOutcome::NotChecked,
        StepCheck::AppFocused(app) => obs.app_name.trim().eq_ignore_ascii_case(app.trim()),
        StepCheck::WindowTitleContains(text) => contains_ci(obs.window_title, text),
        StepCheck::ScreenTextContains(text) => {
            contains_ci(obs.window_title, text)
                || obs.screen_lines.iter().any(|line| contains_ci(line, text))
        }
        StepCheck::FileExists(raw) => match expand_home_path(raw) {
            Some(path) => path.exists(),
            None => return CheckOutcome::NotChecked,
        },
    };
    if passed {
        CheckOutcome::Passed
    } else {
        CheckOutcome::Failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs<'a>(app: &'a str, title: &'a str, lines: &'a [String]) -> CheckObservation<'a> {
        CheckObservation {
            app_name: app,
            window_title: title,
            screen_lines: lines,
        }
    }

    #[test]
    fn from_parts_rejects_unknown_and_empty() {
        assert_eq!(StepCheck::from_parts("teleport", "x"), StepCheck::None);
        assert_eq!(StepCheck::from_parts("app_focused", "   "), StepCheck::None);
        assert_eq!(StepCheck::from_parts("none", "Notes"), StepCheck::None);
        assert_eq!(
            StepCheck::from_parts(" Window_Title_Contains ", " Inbox "),
            StepCheck::WindowTitleContains("Inbox".into())
        );
    }

    #[test]
    fn file_exists_requires_home_path() {
        assert!(matches!(
            StepCheck::from_parts("file_exists", "~/Desktop/a.txt"),
            StepCheck::FileExists(_)
        ));
        assert_eq!(StepCheck::from_parts("file_exists", "relative/a.txt"), StepCheck::None);
        assert_eq!(StepCheck::from_parts("file_exists", "/etc/passwd"), StepCheck::None);
        assert_eq!(StepCheck::from_parts("file_exists", "~/../../etc/passwd"), StepCheck::None);
    }

    #[test]
    fn evaluates_title_app_and_screen_text() {
        let lines = vec!["[4] (Button) \"Sent\" @(x=0.1)".to_string()];
        let o = obs("Mail", "Inbox – Work", &lines);
        assert_eq!(evaluate_check(&StepCheck::AppFocused("mail".into()), &o), CheckOutcome::Passed);
        assert_eq!(evaluate_check(&StepCheck::AppFocused("Notes".into()), &o), CheckOutcome::Failed);
        assert_eq!(
            evaluate_check(&StepCheck::WindowTitleContains("inbox".into()), &o),
            CheckOutcome::Passed
        );
        assert_eq!(
            evaluate_check(&StepCheck::ScreenTextContains("SENT".into()), &o),
            CheckOutcome::Passed
        );
        assert_eq!(
            evaluate_check(&StepCheck::ScreenTextContains("Draft".into()), &o),
            CheckOutcome::Failed
        );
        assert_eq!(evaluate_check(&StepCheck::None, &o), CheckOutcome::NotChecked);
    }

    #[test]
    fn evaluates_file_exists() {
        let home = std::env::var("HOME").unwrap();
        let o = obs("", "", &[]);
        assert_eq!(evaluate_check(&StepCheck::FileExists(home.clone()), &o), CheckOutcome::Passed);
        assert_eq!(
            evaluate_check(&StepCheck::FileExists(format!("{home}/definitely-missing-roso-file")), &o),
            CheckOutcome::Failed
        );
    }

    #[test]
    fn strong_checks() {
        assert!(StepCheck::ScreenTextContains("x".into()).is_strong());
        assert!(StepCheck::FileExists("~/x".into()).is_strong());
        assert!(!StepCheck::AppFocused("x".into()).is_strong());
        assert!(!StepCheck::None.is_strong());
    }

    #[test]
    fn serializes_as_type_and_value() {
        let v = serde_json::to_value(StepCheck::AppFocused("Notes".into())).unwrap();
        assert_eq!(v, serde_json::json!({"type": "app_focused", "value": "Notes"}));
    }
}
