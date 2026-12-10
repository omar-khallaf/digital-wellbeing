//! Dashboard screen — daily usage overview with charts and app list.
//!
//! Data flow: Repository → `build_dashboard_viewmodel()` → `DashboardViewModel`
//! → `DashboardScreen` entity (`ui/screen.rs`, owns VM + lists + charts +
//! watch receiver) → `DashboardView` render pass.

pub mod data;
mod domain;
mod timeline;
mod ui;
mod viewmodel;

pub use data::*;
pub use domain::*;
pub use timeline::*;
pub use ui::*;
pub use viewmodel::*;
