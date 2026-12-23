use super::app::PendingAction;
use crossterm::event::KeyCode;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum State {
    On,
    Off,
    Warn,
    Error,
    Info,
    Muted,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum CardRow {
    Kv(String, String),
    Section(String),
    Text(String),
    Dim(String),
    Warn(String),
    Error(String),
    Device {
        id: String,
        name: String,
        status: String,
        state: State,
        hint: String,
    },
}

impl CardRow {
    pub fn kv(key: &str, value: &str) -> Self {
        Self::Kv(key.into(), value.into())
    }
    pub fn section(title: &str) -> Self {
        Self::Section(title.into())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionKey {
    Toggle,
    Restart,
    Edit,
    Pair,
    Clean,
    Sync,
}
impl ActionKey {
    pub fn matches(self, code: KeyCode) -> bool {
        match self {
            Self::Toggle => matches!(code, KeyCode::Enter | KeyCode::Char(' ' | 't')),
            _ => matches!(code,KeyCode::Char(c) if self.hint().starts_with(c)),
        }
    }
    pub fn hint(self) -> &'static str {
        match self {
            Self::Toggle => "Space",
            Self::Restart => "R",
            Self::Edit => "e",
            Self::Pair => "p",
            Self::Clean => "x",
            Self::Sync => "a",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Execution {
    Builtin(super::adapters::Control),
    Foreground(PendingAction),
    Background(PendingAction),
    Provider {
        provider_id: String,
        action_id: String,
        mode: crate::hardware_providers::ProviderActionMode,
        pause: super::app::PauseMode,
        edit_path: Option<String>,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CardAction {
    pub key: ActionKey,
    pub label: String,
    pub execution: Execution,
}

/// A masked presentation replaces both the summary and the whole inspector. In
/// particular, a device name can occur on either side of a key/value pair.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Presentation {
    pub subtitle: String,
    pub rows: Vec<CardRow>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ControlCard {
    pub id: String,
    pub title: String,
    pub state: State,
    pub state_label: String,
    pub heading: String,
    #[serde(flatten)]
    pub content: Presentation,
    pub masked: Option<Presentation>,
    pub latency_key: Option<String>,
    pub latency_title: Option<String>,
    pub rtt_ms: Option<f64>,
    pub latency_warn_ms: Option<f64>,
    pub latency_paused_msg: Option<String>,
    pub interface: Option<(String, String)>,
    pub actions: Vec<CardAction>,
}
impl ControlCard {
    pub fn presentation(&self, mask: bool) -> &Presentation {
        if mask && let Some(masked) = &self.masked {
            masked
        } else {
            &self.content
        }
    }
}
