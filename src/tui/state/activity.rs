//! Typed TUI lifecycle activity replacing stringly-typed `phase: String`.
use std::borrow::Cow;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::tui) enum Activity {
    #[default]
    Idle,
    Loading,
    Deleting,
    Starting,
    Fetching,
    Uploading,
    Running,
    Working,
    Thinking(Option<String>),
    Answering,
    Streaming(usize),
    Tool(String),
    Stage(String),
    AwaitingApproval {
        has_always: bool,
    },
    Cancelling,
    Finished(String),
}

impl Activity {
    pub(in crate::tui) fn is_loading(&self) -> bool {
        matches!(self, Self::Loading)
    }

    pub(in crate::tui) fn is_fetching(&self) -> bool {
        matches!(self, Self::Fetching)
    }

    pub(in crate::tui) fn is_deleting(&self) -> bool {
        matches!(self, Self::Deleting)
    }

    pub(in crate::tui) fn is_completed(&self) -> bool {
        matches!(self, Self::Finished(state) if state == "completed")
    }

    pub(in crate::tui) fn label(&self) -> Cow<'_, str> {
        match self {
            Self::Idle => Cow::Borrowed("ready"),
            Self::Loading => Cow::Borrowed("loading"),
            Self::Deleting => Cow::Borrowed("deleting"),
            Self::Starting => Cow::Borrowed("starting"),
            Self::Fetching => Cow::Borrowed("fetching"),
            Self::Uploading => Cow::Borrowed("uploading"),
            Self::Running => Cow::Borrowed("running"),
            Self::Working => Cow::Borrowed("working"),
            Self::Thinking(Some(detail)) => Cow::Borrowed(detail.as_str()),
            Self::Thinking(None) => Cow::Borrowed("thinking"),
            Self::Answering => Cow::Borrowed("answering"),
            Self::Streaming(chars) => Cow::Owned(format!("stream {chars}c")),
            Self::Tool(tool) => Cow::Owned(format!("tool:{tool}")),
            Self::Stage(stage) => Cow::Borrowed(stage.as_str()),
            Self::AwaitingApproval { has_always: true } => Cow::Borrowed("approval (Y/A/N)"),
            Self::AwaitingApproval { has_always: false } => Cow::Borrowed("approval (Y/N)"),
            Self::Cancelling => Cow::Borrowed("cancelling"),
            Self::Finished(state) => {
                if state.is_empty() {
                    Cow::Borrowed("finished")
                } else {
                    Cow::Borrowed(state.as_str())
                }
            }
        }
    }

    pub(in crate::tui) fn hint_label(&self) -> Cow<'_, str> {
        match self {
            Self::Running | Self::Working => Cow::Borrowed("working..."),
            Self::Answering => Cow::Borrowed("generating..."),
            Self::Loading => Cow::Borrowed("loading..."),
            Self::Fetching => Cow::Borrowed("fetching url..."),
            Self::Uploading => Cow::Borrowed("uploading..."),
            Self::Deleting => Cow::Borrowed("deleting..."),
            other => other.label(),
        }
    }
}
