//! App entity — the top-level GPUI view that owns tab state, input entities,
//! and stores the latest ViewModels received from background flows.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use gpui::prelude::*;
use gpui::*;

use gpui_component::calendar::Date;
use gpui_component::date_picker::{DatePickerEvent, DatePickerState};
use gpui_component::input::{InputEvent, InputState, NumberInputEvent, StepAction};
use gpui_component::list::ListState;

use wellbeing_core::AppClass;

use super::domain::{AppState, Tab};
use crate::chart::DailyBarChartView;
use crate::components::{PolListDelegate, RepAppsDelegate, RepDomainsDelegate, RepTitlesDelegate};
use crate::dashboard;
use crate::policies;
use crate::reports;

/// Top-level app view — the single GPUI entity for the entire window.
pub struct App {
    pub(crate) active_tab: Tab,
    pub(crate) state: Arc<AppState>,
    /// Dashboard screen entity (owns its VM, lists, charts, receiver).
    /// Shell embeds it as a child element; never updates it from render.
    pub(crate) dashboard: Entity<dashboard::DashboardScreen>,
    /// Shell copy of the dashboard bridge flag, kept fresh by observing
    /// the dashboard entity (sidebar footer only — repaint scoped to
    /// the shell, and only when the flag actually flips).
    pub(crate) bridge_connected: bool,
    _dashboard_sub: gpui::Subscription,
    pub(crate) policies_vm: Option<Arc<policies::PoliciesViewModel>>,
    pub(crate) reports_vm: Option<Arc<reports::ReportsViewModel>>,
    /// Live editing state for the policy editor (target + form).
    pub(crate) policy_edit: Option<(policies::PolicyTarget, policies::PolicyConfigForm)>,
    /// Policy id currently being edited (None = creating new).
    pub(crate) policy_edit_id: Option<wellbeing_core::PolicyId>,
    /// Track last synced policy id to avoid resetting inputs on every render.
    pub(crate) last_synced_policy_edit_id: Option<wellbeing_core::PolicyId>,
    pub(crate) time_limit_input: Option<Entity<InputState>>,
    pub(crate) app_class_input: Option<Entity<InputState>>,
    pub(crate) domain_input: Option<Entity<InputState>>,
    pub(crate) priority_input: Option<Entity<InputState>>,
    pub(crate) schedule_start_hour: Option<Entity<InputState>>,
    pub(crate) schedule_start_minute: Option<Entity<InputState>>,
    pub(crate) schedule_end_hour: Option<Entity<InputState>>,
    pub(crate) schedule_end_minute: Option<Entity<InputState>>,
    pub(crate) show_custom_range: bool,
    pub(crate) date_picker: Option<Entity<DatePickerState>>,
    /// Complete custom range reported by the picker, awaiting Apply.
    pub(crate) custom_range_pending: Option<wellbeing_core::DateRange>,
    _date_picker_sub: Option<gpui::Subscription>,
    /// Held gpui Task for in-flight policy save/delete operations.
    /// Kept alive until the D-Bus call completes — dropping it would cancel.
    pub(crate) policy_task: Option<gpui::Task<()>>,

    // ── InputState event subscriptions (kept alive to receive events) ──
    _policy_time_limit_sub: Option<gpui::Subscription>,
    _policy_app_class_sub: Option<gpui::Subscription>,
    _policy_domain_sub: Option<gpui::Subscription>,
    _policy_priority_sub: Option<gpui::Subscription>,

    /// Repository for policy CRUD operations (injected from main).
    pub(crate) policies_repo: Option<crate::policies::data::PoliciesRepo>,
    /// Broadcast sender to trigger the reports background flow refresh.
    pub(crate) reports_refresh_tx: Option<tokio::sync::broadcast::Sender<()>>,
    /// Broadcast sender to trigger the policies background flow refresh.
    pub(crate) pol_refresh_tx: Option<tokio::sync::broadcast::Sender<()>>,
    /// Broadcast sender to trigger the dashboard background flow refresh
    /// (activation catch-up on tab switch).
    pub(crate) dash_refresh_tx: Option<tokio::sync::broadcast::Sender<()>>,

    // ── gpui-component `List` state entities ────────────────────────────
    // Lazily initialised during the first `render()` pass, then reused.
    pub(crate) daily_bar_view: Option<Entity<DailyBarChartView<crate::reports::DailyBar>>>,

    // Reports
    pub(crate) rep_apps_list: Option<Entity<ListState<RepAppsDelegate>>>,
    pub(crate) rep_domains_list: Option<Entity<ListState<RepDomainsDelegate>>>,
    pub(crate) rep_titles_list: Option<Entity<ListState<RepTitlesDelegate>>>,

    // Policies
    pub(crate) pol_list: Option<Entity<ListState<PolListDelegate>>>,
}

impl App {
    pub fn new(
        state: Arc<AppState>,
        dashboard: Entity<dashboard::DashboardScreen>,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        // Keep the shell's bridge flag fresh without taking dashboard
        // traffic: observe the screen entity, notify the shell only
        // when the flag flips.
        let _dashboard_sub = cx.observe(
            &dashboard,
            |this: &mut App,
             dash: Entity<dashboard::DashboardScreen>,
             cx: &mut Context<'_, App>| {
                let connected = dash.read(cx).bridge_connected();
                if connected != this.bridge_connected {
                    this.bridge_connected = connected;
                    cx.notify();
                }
            },
        );
        let bridge_connected = dashboard.read(cx).bridge_connected();
        Self {
            active_tab: Tab::Dashboard,
            state,
            dashboard,
            bridge_connected,
            _dashboard_sub,
            policies_vm: None,
            reports_vm: None,
            policy_edit: None,
            policy_edit_id: None,
            last_synced_policy_edit_id: None,
            time_limit_input: None,
            app_class_input: None,
            domain_input: None,
            priority_input: None,
            schedule_start_hour: None,
            schedule_start_minute: None,
            schedule_end_hour: None,
            schedule_end_minute: None,
            show_custom_range: false,
            date_picker: None,
            custom_range_pending: None,
            _date_picker_sub: None,
            policy_task: None,
            _policy_time_limit_sub: None,
            _policy_app_class_sub: None,
            _policy_domain_sub: None,
            _policy_priority_sub: None,
            policies_repo: None,
            reports_refresh_tx: None,
            pol_refresh_tx: None,
            dash_refresh_tx: None,

            daily_bar_view: None,
            rep_apps_list: None,
            rep_domains_list: None,
            rep_titles_list: None,
            pol_list: None,
        }
    }

    pub fn switch_tab(&mut self, tab: Tab, cx: &mut Context<'_, Self>) {
        self.active_tab = tab;
        // Publish the active screen for the background flows (they
        // defer fetches while hidden), then nudge the newly-active
        // screen's flow: it performs a catch-up fetch only if it
        // marked itself dirty (or never loaded) while hidden.
        self.state.active_tab.store(tab.code(), Ordering::Relaxed);
        let tx = match tab {
            Tab::Dashboard => &self.dash_refresh_tx,
            Tab::Policies => &self.pol_refresh_tx,
            Tab::Reports => &self.reports_refresh_tx,
        };
        if let Some(tx) = tx {
            let _ = tx.send(());
        }
        cx.notify();
    }

    /// Mutable access to the policies VM with copy-on-write: the VM is
    /// shared as `Arc` for cheap per-render threading, so editor
    /// mutations (validation errors) clone-on-write only when another
    /// `Arc` reference is still live.
    pub(crate) fn policies_vm_mut(&mut self) -> Option<&mut policies::PoliciesViewModel> {
        self.policies_vm.as_mut().map(Arc::make_mut)
    }

    pub fn set_policy_task(&mut self, task: gpui::Task<()>) {
        self.policy_task = Some(task);
    }

    pub fn set_policies_repo(&mut self, repo: crate::policies::data::PoliciesRepo) {
        self.policies_repo = Some(repo);
    }

    pub fn set_reports_refresh_tx(&mut self, tx: tokio::sync::broadcast::Sender<()>) {
        self.reports_refresh_tx = Some(tx);
    }

    pub fn set_pol_refresh_tx(&mut self, tx: tokio::sync::broadcast::Sender<()>) {
        self.pol_refresh_tx = Some(tx);
    }

    pub fn set_dash_refresh_tx(&mut self, tx: tokio::sync::broadcast::Sender<()>) {
        self.dash_refresh_tx = Some(tx);
    }

    pub fn set_policies_vm(&mut self, vm: Option<Arc<crate::policies::PoliciesViewModel>>) {
        self.policies_vm = vm;
    }

    pub fn set_reports_vm(&mut self, vm: Option<Arc<crate::reports::ReportsViewModel>>) {
        self.reports_vm = vm;
    }

    pub(crate) fn mode_label(&self) -> &'static str {
        match self.state.mode {
            super::domain::RenderMode::Admin => "Admin",
            super::domain::RenderMode::User => "User",
        }
    }

    pub(crate) fn connection_status_label(&self) -> String {
        match self.state.connection_status.try_read().ok() {
            Some(status) => match &*status {
                crate::dbus::ConnectionStatus::Connected(crate::dbus::BusType::System) => {
                    "Connected (System)".into()
                }
                crate::dbus::ConnectionStatus::Connected(crate::dbus::BusType::Session) => {
                    "Connected (Session)".into()
                }
                crate::dbus::ConnectionStatus::Disconnected => "Disconnected".into(),
            },
            None => "Unknown".into(),
        }
    }

    /// Bridge status for the sidebar footer, from the shell's observed
    /// copy of the dashboard flag (refreshed by dashboard fetches; a
    /// bridge connecting on its own may lag until the next dashboard
    /// refresh).
    pub(crate) fn bridge_status_label(&self) -> (&'static str, bool) {
        if self.bridge_connected {
            ("Bridge connected", true)
        } else {
            ("Bridge not connected", false)
        }
    }

    /// Ensure the custom-range DatePicker entity exists; call from `render()`.
    ///
    /// Calendar selection emits `Change` only for complete ranges
    /// (pinned-rev `emit_change` gates on `is_complete()`), so a complete
    /// selection is stored as a pending range and applied via the
    /// selector's Apply button — never auto-applied mid-selection.
    /// `clean()` bypasses that gate with an empty range, so any
    /// incomplete `Change` clears the pending range (disabling Apply).
    pub(crate) fn ensure_date_picker(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.date_picker.is_none() {
            let entity = cx.new(|cx| DatePickerState::range(window, cx).date_format("%Y-%m-%d"));
            self._date_picker_sub = Some(cx.subscribe(
                &entity,
                |this: &mut App, _state, event: &DatePickerEvent, cx: &mut Context<'_, App>| {
                    let DatePickerEvent::Change(value) = event;
                    this.custom_range_pending = match value.date() {
                        Date::Range(Some(start), Some(end)) => {
                            match (
                                crate::components::civil_to_naive(start),
                                crate::components::civil_to_naive(end),
                            ) {
                                (Some(start), Some(end)) if start <= end => {
                                    Some(wellbeing_core::DateRange { start, end })
                                }
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    cx.notify();
                },
            ));
            self.date_picker = Some(entity);
        }
    }

    /// Ensure policy-editor InputState entities exist; call from `render()`.
    ///
    /// Precondition: `self.policy_edit.is_some()` (caller checks first).
    ///
    /// Creates InputState entities lazily (once per editor open).  Initial
    /// value sync happens inside `cx.new` at creation time — no separate
    /// `entity.update` + notify during render.
    ///
    /// When the user switches to a different policy while the editor is
    /// already open, `needs_sync` is true and the existing InputState values
    /// are replaced via `entity.update(cx, …)`.  This ONE extra flush per
    /// policy switch is unavoidable (the InputState owns its value, and the
    /// form state changed behind it).
    pub(crate) fn ensure_policy_editor_inputs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some((target, form)) = &self.policy_edit else {
            self.time_limit_input = None;
            self.app_class_input = None;
            self.domain_input = None;
            self.priority_input = None;
            self._policy_time_limit_sub = None;
            self._policy_app_class_sub = None;
            self._policy_domain_sub = None;
            self._policy_priority_sub = None;
            return;
        };
        let is_domain_target = matches!(target, policies::PolicyTarget::Domain(_));
        let needs_sync = self.last_synced_policy_edit_id != self.policy_edit_id
            && self.time_limit_input.is_some();

        // ── Time-limit input ────────────────────────────────────────────
        if self.time_limit_input.is_none() {
            let desired = form.time_limit_minutes.to_string();
            let entity: Entity<InputState> = cx.new(|cx| {
                let mut s = InputState::new(window, cx).submit_on_enter(true);
                s.set_value(desired, window, cx);
                s
            });
            self._policy_time_limit_sub = Some(cx.subscribe_in(
                &entity,
                window,
                |this: &mut App,
                 state: &Entity<InputState>,
                 event: &NumberInputEvent,
                 window: &mut Window,
                 cx: &mut Context<'_, App>| {
                    match event {
                        NumberInputEvent::Step(StepAction::Increment) => {
                            let cur = state.read(cx).value().parse::<i64>().unwrap_or(0);
                            let new_val = cur + 1;
                            state.update(cx, |input, cx| {
                                input.set_value(new_val.to_string(), window, cx);
                            });
                            if let Some((_, ref mut form)) = this.policy_edit {
                                form.time_limit_minutes = new_val;
                            }
                        }
                        NumberInputEvent::Step(StepAction::Decrement) => {
                            let cur = state.read(cx).value().parse::<i64>().unwrap_or(0);
                            let new_val = (cur - 1).max(0);
                            state.update(cx, |input, cx| {
                                input.set_value(new_val.to_string(), window, cx);
                            });
                            if let Some((_, ref mut form)) = this.policy_edit {
                                form.time_limit_minutes = new_val;
                            }
                        }
                    }
                },
            ));
            self.time_limit_input = Some(entity);
            // Mark synced: the `cx.new` callback already pushed the correct
            // value into the InputState, so the first render is correct.
            self.last_synced_policy_edit_id = self.policy_edit_id;
        }

        // ── App-class input ─────────────────────────────────────────────
        if self.app_class_input.is_none() {
            let desired = form.app_class.to_string();
            let entity = cx.new(|cx| {
                let mut s = InputState::new(window, cx).placeholder("e.g. firefox, kitty, Code");
                if !desired.is_empty() {
                    s.set_value(desired, window, cx);
                }
                s
            });
            self._policy_app_class_sub = Some(cx.subscribe(
                &entity,
                |this: &mut App,
                 state: Entity<InputState>,
                 event: &InputEvent,
                 cx: &mut Context<'_, App>| {
                    if let InputEvent::Change = event {
                        let val = state.read(cx).value().to_string();
                        if let Some((_, ref mut form)) = this.policy_edit {
                            form.app_class =
                                AppClass::new(&val).unwrap_or_else(|_| form.app_class.clone());
                        }
                    }
                },
            ));
            self.app_class_input = Some(entity);
            self.last_synced_policy_edit_id = self.policy_edit_id;
        }

        // ── Domain input ────────────────────────────────────────────────
        // Prefilled only when the editor opens on a Domain target, so an
        // existing domain pattern round-trips; otherwise starts empty.
        if self.domain_input.is_none() {
            let desired = if is_domain_target {
                form.domain.to_string()
            } else {
                String::new()
            };
            let entity = cx.new(|cx| {
                let mut s =
                    InputState::new(window, cx).placeholder("e.g. youtube.com, *.example.com");
                if !desired.is_empty() {
                    s.set_value(desired, window, cx);
                }
                s
            });
            self._policy_domain_sub = Some(cx.subscribe(
                &entity,
                |this: &mut App,
                 state: Entity<InputState>,
                 event: &InputEvent,
                 cx: &mut Context<'_, App>| {
                    if let InputEvent::Change = event {
                        let val = state.read(cx).value().to_string();
                        if let Ok(pattern) = wellbeing_core::DomainPattern::new(&val)
                            && let Some((_, ref mut form)) = this.policy_edit
                        {
                            form.domain = pattern;
                        }
                    }
                },
            ));
            self.domain_input = Some(entity);
            self.last_synced_policy_edit_id = self.policy_edit_id;
        }

        // ── Priority input ──────────────────────────────────────────────
        if self.priority_input.is_none() {
            let desired = form.priority.to_string();
            let entity: Entity<InputState> = cx.new(|cx| {
                let mut s = InputState::new(window, cx).submit_on_enter(true);
                s.set_value(desired, window, cx);
                s
            });
            self._policy_priority_sub = Some(cx.subscribe_in(
                &entity,
                window,
                |this: &mut App,
                 state: &Entity<InputState>,
                 event: &NumberInputEvent,
                 window: &mut Window,
                 cx: &mut Context<'_, App>| {
                    match event {
                        NumberInputEvent::Step(StepAction::Increment) => {
                            let cur = state.read(cx).value().parse::<i64>().unwrap_or(100);
                            let new_val = cur + 1;
                            state.update(cx, |input, cx| {
                                input.set_value(new_val.to_string(), window, cx);
                            });
                            if let Some((_, ref mut form)) = this.policy_edit {
                                form.priority = new_val;
                            }
                        }
                        NumberInputEvent::Step(StepAction::Decrement) => {
                            let cur = state.read(cx).value().parse::<i64>().unwrap_or(100);
                            let new_val = (cur - 1).max(1);
                            state.update(cx, |input, cx| {
                                input.set_value(new_val.to_string(), window, cx);
                            });
                            if let Some((_, ref mut form)) = this.policy_edit {
                                form.priority = new_val;
                            }
                        }
                    }
                },
            ));
            self.priority_input = Some(entity);
            self.last_synced_policy_edit_id = self.policy_edit_id;
        }

        // ── Re-sync when user switches to a different policy ────────────
        // This path runs ONCE per policy switch.  The `entity.update` here
        // does call `set_value` → `cx.notify()` on the InputState, which
        // triggers one extra render frame.  Acceptable — it's a user-initiated
        // action, not a loop.
        if needs_sync {
            if let Some(ref entity) = self.time_limit_input {
                let desired = form.time_limit_minutes.to_string();
                entity.update(cx, |state, cx| {
                    if state.value() != desired.as_str() {
                        state.set_value(desired, window, cx);
                    }
                });
            }
            if let Some(ref entity) = self.app_class_input {
                let desired = form.app_class.to_string();
                entity.update(cx, |state, cx| {
                    if state.value() != desired.as_str() {
                        state.set_value(desired, window, cx);
                    }
                });
            }
            if let Some(ref entity) = self.domain_input
                && matches!(
                    self.policy_edit.as_ref().map(|(t, _)| t),
                    Some(policies::PolicyTarget::Domain(_))
                )
            {
                let desired = form.domain.to_string();
                entity.update(cx, |state, cx| {
                    if state.value() != desired.as_str() {
                        state.set_value(desired, window, cx);
                    }
                });
            }
            if let Some(ref entity) = self.priority_input {
                let desired = form.priority.to_string();
                entity.update(cx, |state, cx| {
                    if state.value() != desired.as_str() {
                        state.set_value(desired, window, cx);
                    }
                });
            }
            self.last_synced_policy_edit_id = self.policy_edit_id;
        }
    }

    /// Ensure policy-schedule InputState entities exist; call from `render()`.
    pub(crate) fn ensure_policy_schedule_inputs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.schedule_start_hour.is_none() {
            let entity = cx.new(|cx| InputState::new(window, cx).placeholder("0-23"));
            self.schedule_start_hour = Some(entity);
        }
        if self.schedule_start_minute.is_none() {
            let entity = cx.new(|cx| InputState::new(window, cx).placeholder("0-59"));
            self.schedule_start_minute = Some(entity);
        }
        if self.schedule_end_hour.is_none() {
            let entity = cx.new(|cx| InputState::new(window, cx).placeholder("0-23"));
            self.schedule_end_hour = Some(entity);
        }
        if self.schedule_end_minute.is_none() {
            let entity = cx.new(|cx| InputState::new(window, cx).placeholder("0-59"));
            self.schedule_end_minute = Some(entity);
        }
    }
}
