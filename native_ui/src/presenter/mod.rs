//! Confirmation, progress, and completion windows for the download workflow.

mod confirmation_commands;
pub(crate) use confirmation_commands::*;
mod completion;
pub(crate) use completion::*;
mod handoff_state;
pub(crate) use handoff_state::*;
mod duplicates;
pub(crate) use duplicates::*;
mod settings;
pub(crate) use settings::*;
mod offers;
pub(crate) use offers::*;
mod events;
pub(crate) use events::*;
#[cfg(any(test, feature = "visual-fixtures"))]
mod fixtures;
#[cfg(any(test, feature = "visual-fixtures"))]
pub(crate) use fixtures::*;
mod confirmation;
pub(crate) use confirmation::*;
mod window;
pub(crate) use window::*;
mod settings_runtime;
pub(crate) use settings_runtime::*;
mod hud;
pub(crate) use hud::*;
mod progress_commands;
pub(crate) use progress_commands::*;
mod format;
pub(crate) use format::*;
