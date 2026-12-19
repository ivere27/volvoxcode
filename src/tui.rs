//! Keyboard-first terminal client with an application-owned service runtime.
mod alerts;
mod cache;
mod canvas;
mod clipboard;
mod debug_log;
mod dirty;
mod editor;
mod features;
mod highlight;
mod hit_map;
mod input_loop;
mod inspector;
mod layout;
mod logo;
mod markdown;
mod mentions;
mod model_picker;
mod notices;
mod platform;
pub(crate) mod preferences;
mod provider_form;
mod reducer;
mod render;
mod selection;
mod skills;
mod snippet_editor;
mod state;
mod theme;
pub(crate) mod thoughts_view;
mod transcript;
mod ui;
mod usage;
mod worker;

pub(crate) use input_loop::run;
pub use input_loop::run_with_client;
use transcript::clip;

#[cfg(test)]
mod tests;
