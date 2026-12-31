use anyhow::Result;
use aws_sdk_sfn::operation::start_execution::StartExecutionError;
use serde_json::{json, Value};

use konductor_common::error::ControlPlaneError;
use konductor_common::streams::EventStream;
use konductor_common::streams_db::lifetime::{release_hold, WorkflowHold};

use crate::handler::Clients;

#[derive(Clone, Copy)]
pub enum WorkflowKind {
    Activation,
    Removal,
}

impl WorkflowKind {
    fn execution_prefix(self) -> &'static str {
        match self {
            Self::Activation => "activate",
            Self::Removal => "remove",
        }
    }
}

pub struct WorkflowStart<'a> {
    pub state_machine_arn: &'a str,
    pub kind: WorkflowKind,
    pub input: Value,
}

/// Starts the workflow of a command that holds `stream`.
///
/// The hold means that no workflow is running for this record. So a name that
/// is already taken belongs to an earlier delivery of this command, whose
/// workflow ended without finishing. That is an error, because reporting
/// success would hide it. The hold is released first: this command can no
/// longer start anything, and must not block one that can. After any other
/// error the workflow may have started, so the hold stays until it lapses.
pub async fn start(
    clients: &Clients,
    streams_table: &str,
    stream: &EventStream,
    hold: WorkflowHold,
    workflow: WorkflowStart<'_>,
) -> Result<()> {
    let WorkflowStart {
        state_machine_arn,
        kind,
        mut input,
    } = workflow;
    input["holdToken"] = json!(hold.token());

    let Err(error) = clients
        .sfn
        .start_execution()
        .state_machine_arn(state_machine_arn)
        .name(format!("{}-{}", kind.execution_prefix(), hold.token()))
        .input(input.to_string())
        .send()
        .await
    else {
        return Ok(());
    };

    let error = error.into_service_error();
    if matches!(error, StartExecutionError::ExecutionAlreadyExists(_)) {
        release_hold(&clients.ddb, streams_table, stream, hold).await?;
    }
    Err(ControlPlaneError::StepFunctions(error.to_string()).into())
}
