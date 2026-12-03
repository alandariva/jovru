//! The classic cluster of a Databricks query tab, in its toolbar: its
//! state, and **Start** or **Stop** (D-0005). Only the user's click starts
//! or stops it; after one, the state is read every 30 seconds until the
//! cluster runs or is stopped ([`jovru::cluster_watch`]). Tabs on the same
//! cluster share one control, so they show the same state and read it once.
use super::*;
use gpui_kit::component::WindowExt as _;
use jovru::cluster_watch::{self, Goal, Step};
use jovru::drivers::databricks::{
    self, ClusterState, ClusterStatus, ComputeKind, DatabricksConfig,
};
use jovru::error_report::ErrorReport;
use std::collections::HashMap;
use std::time::Instant;

/// The controls alive, by cluster, so tabs on one cluster share one.
#[derive(Default)]
struct ClusterControls(HashMap<String, WeakEntity<ClusterControl>>);

impl Global for ClusterControls {}

pub(super) struct ClusterControl {
    options: serde_json::Value,
    name: String,
    status: Option<ClusterStatus>,
    /// A read, a start or a stop is on its way to Databricks.
    busy: bool,
    /// The start or the stop being followed, and when it was asked for.
    watch: Option<(Goal, Instant)>,
    /// How the last read or request ended, when it did not go as asked.
    note: Option<(Tone, String)>,
    /// Bumped by each request, so a late answer to an earlier one is dropped.
    revision: u64,
    work: Option<Task<()>>,
    cancel: CancellationToken,
}

/// The control of `input`'s classic cluster, shared with the other tabs on
/// it; `None` for any other connection.
pub(super) fn control_for(
    input: &ResolvedConnection,
    cx: &mut App,
) -> Option<Entity<ClusterControl>> {
    if input.config.driver != DriverKind::Databricks {
        return None;
    }
    let config = DatabricksConfig::parse(&input.config.options).ok()?;
    if config.compute != ComputeKind::Cluster {
        return None;
    }
    let id = config.cluster_id.clone()?;
    let key = serde_json::json!([config.profile, config.cli_path, id]).to_string();
    let controls = cx.default_global::<ClusterControls>();
    controls.0.retain(|_, weak| weak.upgrade().is_some());
    if let Some(control) = controls.0.get(&key).and_then(WeakEntity::upgrade) {
        return Some(control);
    }
    let name = config.compute_name.clone().unwrap_or_else(|| id.clone());
    let options = input.config.options.clone();
    let control = cx.new(|cx| {
        let mut control = ClusterControl {
            options,
            name,
            status: None,
            busy: false,
            watch: None,
            note: None,
            revision: 0,
            work: None,
            cancel: CancellationToken::new(),
        };
        // Reading the state never starts the cluster.
        control.read(cx);
        control
    });
    cx.default_global::<ClusterControls>()
        .0
        .insert(key, control.downgrade());
    Some(control)
}

fn state_name(state: ClusterState) -> &'static str {
    match state {
        ClusterState::Pending => tr!("Starting"),
        ClusterState::Running => tr!("Running"),
        ClusterState::Restarting => tr!("Restarting"),
        ClusterState::Resizing => tr!("Resizing"),
        ClusterState::Terminating => tr!("Stopping"),
        ClusterState::Terminated => tr!("Terminated"),
        ClusterState::Error => tr!("Error"),
        ClusterState::Unknown => tr!("Unknown state"),
    }
}

fn state_color(state: ClusterState) -> u32 {
    if state.is_running() {
        colors().mint
    } else if state.is_changing() {
        colors().amber
    } else if state == ClusterState::Error {
        colors().red
    } else {
        colors().faint
    }
}

impl ClusterControl {
    /// Reads the state now, without starting or stopping anything.
    fn read(&mut self, cx: &mut Context<Self>) {
        self.watch = None;
        self.note = None;
        let revision = self.next_revision();
        self.work = Some(cx.spawn(async move |weak, cx| {
            let Ok((options, cancel)) =
                weak.update(cx, |this, _| (this.options.clone(), this.cancel.clone()))
            else {
                return;
            };
            let result =
                backend::run(async move { databricks::cluster_status(&options, cancel).await })
                    .await;
            let _ = weak.update(cx, |this, cx| {
                if this.revision == revision {
                    this.busy = false;
                    this.take_status(result);
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    /// Asks Databricks to start or stop the cluster, then follows it.
    fn ask(&mut self, goal: Goal, cx: &mut Context<Self>) {
        self.note = None;
        let revision = self.next_revision();
        self.work = Some(cx.spawn(async move |weak, cx| {
            let Ok((options, cancel)) =
                weak.update(cx, |this, _| (this.options.clone(), this.cancel.clone()))
            else {
                return;
            };
            let asked = match goal {
                Goal::Start => {
                    let (options, cancel) = (options.clone(), cancel.clone());
                    backend::run(async move { databricks::start_cluster(&options, cancel).await })
                        .await
                }
                Goal::Stop => {
                    let (options, cancel) = (options.clone(), cancel.clone());
                    backend::run(async move { databricks::stop_cluster(&options, cancel).await })
                        .await
                }
            };
            let since = Instant::now();
            let accepted = weak
                .update(cx, |this, cx| {
                    if this.revision != revision {
                        return false;
                    }
                    let accepted = match asked {
                        Ok(()) => {
                            this.watch = Some((goal, since));
                            true
                        }
                        Err(error) => {
                            this.busy = false;
                            this.note = Some((Tone::Error, failure(&error)));
                            false
                        }
                    };
                    cx.notify();
                    accepted
                })
                .unwrap_or(false);
            if !accepted {
                return;
            }
            loop {
                cx.background_executor()
                    .timer(cluster_watch::POLL_EVERY)
                    .await;
                let (read_options, read_cancel) = (options.clone(), cancel.clone());
                let result = backend::run(async move {
                    databricks::cluster_status(&read_options, read_cancel).await
                })
                .await;
                let go_on = weak
                    .update(cx, |this, cx| {
                        if this.revision != revision {
                            return false;
                        }
                        let step = match &result {
                            Ok(status) => cluster_watch::step(goal, status.state, since.elapsed()),
                            // A failed read is tried again at the next check.
                            Err(_) if since.elapsed() < cluster_watch::WATCH_LIMIT => Step::Wait,
                            Err(_) => Step::GaveUp,
                        };
                        this.take_status(result);
                        match step {
                            Step::Wait | Step::Reached => {}
                            Step::Failed => {
                                this.note = Some((
                                    Tone::Error,
                                    tr!("The cluster stopped before it was running.").to_owned(),
                                ));
                            }
                            Step::GaveUp => {
                                this.note = Some((
                                    Tone::Warning,
                                    tr!(
                                        "The cluster did not settle within an hour; the tab stopped checking. Refresh to read its state."
                                    )
                                    .to_owned(),
                                ));
                            }
                        }
                        let go_on = step == Step::Wait;
                        if !go_on {
                            this.watch = None;
                            this.busy = false;
                        }
                        cx.notify();
                        go_on
                    })
                    .unwrap_or(false);
                if !go_on {
                    break;
                }
            }
        }));
        cx.notify();
    }

    fn next_revision(&mut self) -> u64 {
        self.revision += 1;
        self.busy = true;
        self.revision
    }

    fn take_status(&mut self, result: DriverResult<ClusterStatus>) {
        match result {
            Ok(status) => {
                self.status = Some(status);
                self.note = None;
            }
            Err(error) => self.note = Some((Tone::Error, failure(&error))),
        }
    }

    fn confirm_stop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let control = cx.entity().downgrade();
        let name = self.name.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let control = control.clone();
            alert
                .title(tr!("Stop the cluster {0}?", name))
                .description(tr!(
                    "Databricks stops it for everyone using it, and the commands running on it end. Its configuration is kept, so it can be started again."
                ))
                .confirm()
                .ok_text(tr!("Stop the cluster"))
                .cancel_text(tr!("Cancel"))
                .width(px(460.))
                .on_ok(move |_, _, cx| {
                    let _ = control.update(cx, |this, cx| this.ask(Goal::Stop, cx));
                    true
                })
        });
    }
}

fn failure(error: &DriverError) -> String {
    ErrorReport::new(error).with_databricks_auth().summary()
}

impl Render for ClusterControl {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.status.as_ref().map(|status| status.state);
        let watching = self.watch.map(|(goal, _)| goal);
        let (text, color) = match (watching, state) {
            (Some(Goal::Start), _) if !state.is_some_and(ClusterState::is_running) => {
                (tr!("Starting"), colors().amber)
            }
            (Some(Goal::Stop), _) if !state.is_some_and(ClusterState::is_stopped) => {
                (tr!("Stopping"), colors().amber)
            }
            (_, Some(state)) => (state_name(state), state_color(state)),
            (_, None) if self.busy => (tr!("Reading state…"), colors().faint),
            (_, None) => (tr!("State unknown"), colors().faint),
        };
        let mut detail = tr!("Classic cluster {0}: {1}.", self.name, text);
        if watching.is_some() {
            detail.push(' ');
            detail.push_str(tr!("The state is checked every 30 seconds."));
        }
        if let Some(message) = self
            .status
            .as_ref()
            .and_then(|status| status.message.as_ref())
        {
            detail.push('\n');
            detail.push_str(message);
        }
        if let Some((_, note)) = &self.note {
            detail.push('\n');
            detail.push_str(note);
        }
        let failed = self.note.as_ref().map(|(tone, _)| *tone);
        let offer = if self.busy {
            None
        } else {
            state.and_then(cluster_watch::offer)
        };
        let status_detail = detail.clone();
        row()
            .gap_1()
            .child(
                row()
                    .id("cluster-state")
                    .role(Role::Status)
                    .aria_label(detail.replace('\n', " "))
                    .gap_1()
                    .px_1()
                    .tooltip(move |window, cx| Tooltip::new(status_detail.clone()).build(window, cx))
                    .child(if watching.is_some() {
                        spinning_icon("cluster-changing", I::LoaderCircle, color).into_any_element()
                    } else {
                        icon(I::Server, color).into_any_element()
                    })
                    .child(
                        div()
                            .max_w(px(160.))
                            .truncate()
                            .text_size(px(12.))
                            .text_color(rgb(colors().muted))
                            .child(self.name.clone()),
                    )
                    .child(div().text_size(px(12.)).text_color(rgb(color)).child(text))
                    .when_some(failed, |s, tone| s.child(icon(tone.icon(), tone.color()))),
            )
            .when(offer == Some(Goal::Start), |s| {
                s.child(
                    button("cluster-start", I::Power, tr!("Start cluster"))
                        .tooltip(|window, cx| {
                            Tooltip::new(tr!(
                                "Start the cluster in Databricks. It takes a few minutes; the state is checked every 30 seconds until it runs."
                            ))
                            .build(window, cx)
                        })
                        .on_click(cx.listener(|this, _, _, cx| this.ask(Goal::Start, cx))),
                )
            })
            .when(offer == Some(Goal::Stop), |s| {
                s.child(
                    button("cluster-stop", I::PowerOff, tr!("Stop cluster"))
                        .tooltip(|window, cx| {
                            Tooltip::new(tr!(
                                "Stop the cluster in Databricks, for everyone using it. Asks first."
                            ))
                            .build(window, cx)
                        })
                        .on_click(
                            cx.listener(|this, _, window, cx| this.confirm_stop(window, cx)),
                        ),
                )
            })
            .when(!self.busy, |s| {
                s.child(
                    icon_button("cluster-refresh", I::RefreshCw, tr!("Read the cluster's state"))
                        .on_click(cx.listener(|this, _, _, cx| this.read(cx))),
                )
            })
    }
}

impl Drop for ClusterControl {
    fn drop(&mut self) {
        // The last tab on the cluster closed: requests on their way end.
        self.cancel.cancel();
    }
}
