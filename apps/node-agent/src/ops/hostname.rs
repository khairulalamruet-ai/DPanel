//! The machine's host name (T20.07), set through the privileged helper.

use std::sync::Arc;

use builtpanel_node_protocol::{AgentError, ErrorCode, Operation, Output};
use builtpanel_priv_helper::{netconf::valid_hostname, protocol::Action};

/// `set_hostname`: checked here, and again by the helper, which does it.
pub async fn set_hostname(
    context: Arc<super::tenant::TenantContext>,
    op: Operation,
) -> Result<Output, AgentError> {
    let Operation::SetHostname { name } = op else {
        return Err(super::wrong_operation());
    };
    if !valid_hostname(&name) {
        return Err(AgentError::new(
            ErrorCode::InvalidArguments,
            "not a full host name",
        ));
    }
    let data = super::resolvers::ask(&context, Action::SetHostname { name: name.clone() }).await?;
    Ok(Output::HostnameSet {
        name: data
            .as_ref()
            .and_then(|d| d["name"].as_str())
            .map_or(name, str::to_owned),
    })
}
