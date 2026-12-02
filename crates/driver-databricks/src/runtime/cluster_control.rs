//! Reading, starting and stopping the connection's classic cluster, only
//! when the user asks for it (D-0005). Discovery, tests and SQL never start
//! compute; these calls are the only ones that change a cluster's state.
use super::{Client, bounded, classic_cluster, error, protocol};
use crate::{ComputeKind, DatabricksConfig};
use jovru_core::*;
use reqwest::Method;
use serde_json::{Value, json};
use std::time::Duration;

/// How long one read, start or stop request may take.
const LIMIT: Duration = Duration::from_secs(60);

/// A classic cluster's state, as Databricks reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClusterState {
    Pending,
    Running,
    Restarting,
    Resizing,
    Terminating,
    Terminated,
    Error,
    Unknown,
}

impl ClusterState {
    fn parse(state: &str) -> Self {
        match state {
            "PENDING" => Self::Pending,
            "RUNNING" => Self::Running,
            "RESTARTING" => Self::Restarting,
            "RESIZING" => Self::Resizing,
            "TERMINATING" => Self::Terminating,
            "TERMINATED" => Self::Terminated,
            "ERROR" => Self::Error,
            _ => Self::Unknown,
        }
    }

    /// SQL can run on it.
    pub fn is_running(self) -> bool {
        matches!(self, Self::Running | Self::Resizing)
    }

    /// It is turned off, so it can be started.
    pub fn is_stopped(self) -> bool {
        matches!(self, Self::Terminated | Self::Error)
    }

    /// It is on its way to running or to stopped.
    pub fn is_changing(self) -> bool {
        matches!(self, Self::Pending | Self::Restarting | Self::Terminating)
    }
}

/// What Databricks says about the cluster: its state and, when it gives
/// one, the reason (`state_message`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterStatus {
    pub state: ClusterState,
    pub message: Option<String>,
}

/// The configured cluster's ID; a warehouse or a profile without compute
/// has none.
fn cluster_id(options: &Value) -> DriverResult<(DatabricksConfig, String)> {
    let config = DatabricksConfig::parse(options)?;
    let id = match (config.compute, config.cluster_id.as_deref()) {
        (ComputeKind::Cluster, Some(id)) => id.to_owned(),
        _ => {
            return Err(DriverError::validation(
                "The connection does not use a classic cluster",
            ));
        }
    };
    Ok((config, id))
}

fn connection(options: &Value) -> ResolvedConnection {
    ResolvedConnection {
        config: ConnectionConfig {
            driver: DriverKind::Databricks,
            options: options.clone(),
        },
        credentials: Credentials::default(),
    }
}

/// Reads the state of the connection's classic cluster. It never starts it.
pub async fn cluster_status(
    options: &Value,
    cancel: CancellationToken,
) -> DriverResult<ClusterStatus> {
    let (_, id) = cluster_id(options)?;
    bounded(&cancel, LIMIT, async {
        let client = Client::new(&connection(options)).await?;
        read_status(&client, &id).await
    })
    .await
}

/// Asks Databricks to start the connection's classic cluster. It returns
/// once the request is accepted; the cluster takes minutes to run.
pub async fn start_cluster(options: &Value, cancel: CancellationToken) -> DriverResult<()> {
    let (_, id) = cluster_id(options)?;
    bounded(&cancel, LIMIT, async {
        let client = Client::new(&connection(options)).await?;
        change(&client, "/api/2.1/clusters/start", &id).await
    })
    .await
}

/// Asks Databricks to stop (terminate) the connection's classic cluster,
/// for everyone using it. The cluster's configuration is kept, so it can be
/// started again; it is not deleted.
pub async fn stop_cluster(options: &Value, cancel: CancellationToken) -> DriverResult<()> {
    let (_, id) = cluster_id(options)?;
    bounded(&cancel, LIMIT, async {
        let client = Client::new(&connection(options)).await?;
        change(&client, "/api/2.1/clusters/delete", &id).await
    })
    .await
}

async fn read_status(client: &Client, id: &str) -> DriverResult<ClusterStatus> {
    let info = client
        .request(
            Method::GET,
            "/api/2.1/clusters/get",
            &[("cluster_id".into(), id.into())],
            None,
        )
        .await?;
    if !info.is_object() {
        return Err(protocol());
    }
    if !classic_cluster(&info) {
        return Err(error(
            ErrorCode::Validation,
            "Command Execution requires a classic all-purpose cluster",
        ));
    }
    Ok(ClusterStatus {
        state: ClusterState::parse(info["state"].as_str().unwrap_or("")),
        message: info["state_message"]
            .as_str()
            .map(str::trim)
            .filter(|message| !message.is_empty())
            .map(str::to_owned),
    })
}

async fn change(client: &Client, path: &str, id: &str) -> DriverResult<()> {
    client
        .request(Method::POST, path, &[], Some(json!({ "cluster_id": id })))
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::tests::fixture;
    use super::*;

    fn on_cluster(client: &mut Client) {
        client.config = DatabricksConfig::parse(
            &json!({"profile":"fixture","compute":"cluster","clusterId":"classic"}),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn the_state_is_read_with_its_reason_and_nothing_starts() {
        let (mut client, task) = fixture(vec![(
            200,
            json!({"cluster_id":"classic","cluster_source":"UI","state":"TERMINATED",
                   "state_message":"Inactive cluster terminated (inactive for 60 minutes)."}),
        )])
        .await;
        on_cluster(&mut client);
        let status = read_status(&client, "classic").await.unwrap();
        assert_eq!(status.state, ClusterState::Terminated);
        assert!(status.state.is_stopped());
        assert_eq!(
            status.message.as_deref(),
            Some("Inactive cluster terminated (inactive for 60 minutes).")
        );
        let requests = task.await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("GET /api/2.1/clusters/get?cluster_id=classic "));
    }

    #[tokio::test]
    async fn a_job_cluster_is_not_controlled() {
        let (client, task) = fixture(vec![(
            200,
            json!({"cluster_source":"JOB","state":"RUNNING"}),
        )])
        .await;
        assert_eq!(
            read_status(&client, "job").await.unwrap_err().code,
            ErrorCode::Validation
        );
        task.await.unwrap();
    }

    #[tokio::test]
    async fn start_and_stop_post_the_cluster_id() {
        let (client, task) = fixture(vec![(200, json!({})), (200, json!({}))]).await;
        change(&client, "/api/2.1/clusters/start", "classic")
            .await
            .unwrap();
        change(&client, "/api/2.1/clusters/delete", "classic")
            .await
            .unwrap();
        let requests = task.await.unwrap();
        assert!(requests[0].starts_with("POST /api/2.1/clusters/start "));
        assert!(requests[1].starts_with("POST /api/2.1/clusters/delete "));
        for request in &requests {
            assert!(
                request.ends_with(r#"{"cluster_id":"classic"}"#),
                "{request}"
            );
        }
    }

    #[tokio::test]
    async fn a_refused_start_keeps_databricks_message() {
        let (client, task) = fixture(vec![(
            400,
            json!({"error_code":"INVALID_STATE",
                   "message":"Cluster classic is in unexpected state Pending."}),
        )])
        .await;
        let failure = change(&client, "/api/2.1/clusters/start", "classic")
            .await
            .unwrap_err();
        assert_eq!(
            failure.message,
            "Cluster classic is in unexpected state Pending."
        );
        task.await.unwrap();
    }

    #[test]
    fn states_say_whether_sql_can_run_and_what_can_be_asked() {
        for (text, running, stopped, changing) in [
            ("RUNNING", true, false, false),
            ("RESIZING", true, false, false),
            ("PENDING", false, false, true),
            ("RESTARTING", false, false, true),
            ("TERMINATING", false, false, true),
            ("TERMINATED", false, true, false),
            ("ERROR", false, true, false),
            ("SOMETHING_NEW", false, false, false),
        ] {
            let state = ClusterState::parse(text);
            assert_eq!(state.is_running(), running, "{text}");
            assert_eq!(state.is_stopped(), stopped, "{text}");
            assert_eq!(state.is_changing(), changing, "{text}");
        }
    }

    #[tokio::test]
    async fn only_a_cluster_connection_is_controlled() {
        let cancel = CancellationToken::new();
        for options in [
            json!({"profile":"fixture","warehouseId":"warehouse"}),
            json!({"profile":"fixture","compute":"cluster"}),
        ] {
            assert_eq!(
                cluster_status(&options, cancel.clone())
                    .await
                    .unwrap_err()
                    .code,
                ErrorCode::Validation
            );
        }
    }
}
