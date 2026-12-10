//! Policies management screen — ViewModel, form types, and gpui components.
//!
//! Data flow: Repository → `PoliciesViewModel` → `PoliciesScreen` entity
//! (`ui/screen.rs`, owns VM + list + editor + receiver) → `PoliciesView`.

pub mod data;
mod domain;
mod ui;

pub use data::*;
pub use domain::*;
pub use ui::*;
