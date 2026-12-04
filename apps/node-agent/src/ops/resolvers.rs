//! The server's resolvers (T20.06): read and set through the privileged helper. Before they are
//! set, each one is asked a question from here (the helper may not open network sockets); when
//! one does not answer, nothing changes.

use std::{net::IpAddr, sync::Arc, time::Duration};

use builtpanel_node_protocol::{AgentError, ErrorCode, MAX_RESOLVERS, Operation, Output};
use builtpanel_priv_helper::protocol::Action;

/// How long one try waits for an answer.
const TRY_WAIT: Duration = Duration::from_millis(1500);
/// Tries per resolver.
const TRIES: usize = 2;

/// A query for the root's name servers (`. NS`, recursion desired): any working recursive
/// resolver answers it.
fn query(id: u16) -> [u8; 17] {
    let [a, b] = id.to_be_bytes();
    [
        a, b, 0x01, 0x00, // recursion desired
        0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // one question
        0x00, // the root
        0x00, 0x02, 0x00, 0x01, // NS, IN
    ]
}

/// The answer is to our question and says it worked.
fn answered(id: u16, reply: &[u8]) -> bool {
    reply.len() >= 12
        && reply[..2] == id.to_be_bytes()
        && reply[2] & 0x80 != 0
        && reply[3] & 0x0f == 0
}

/// Whether a resolver answers a question.
async fn answers(server: IpAddr) -> bool {
    let bind: std::net::SocketAddr = if server.is_ipv4() {
        ([0, 0, 0, 0], 0).into()
    } else {
        (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let Ok(socket) = tokio::net::UdpSocket::bind(bind).await else {
        return false;
    };
    if socket.connect((server, 53)).await.is_err() {
        return false;
    }
    for _ in 0..TRIES {
        // The random tail of a new UUID.
        let u = uuid::Uuid::now_v7();
        let id = u16::from_be_bytes([u.as_bytes()[14], u.as_bytes()[15]]);
        if socket.send(&query(id)).await.is_err() {
            return false;
        }
        let mut reply = [0u8; 1500];
        let deadline = tokio::time::Instant::now() + TRY_WAIT;
        while let Ok(Ok(n)) = tokio::time::timeout_at(deadline, socket.recv(&mut reply)).await {
            if answered(id, &reply[..n]) {
                return true;
            }
        }
    }
    false
}

fn helper_answer(data: Option<serde_json::Value>) -> Result<Output, AgentError> {
    let data = data.unwrap_or_default();
    let servers = data["servers"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    Ok(Output::Resolvers {
        servers,
        via: data["via"].as_str().unwrap_or("resolv.conf").to_owned(),
    })
}

pub(crate) async fn ask(
    context: &super::tenant::TenantContext,
    action: Action,
) -> Result<Option<serde_json::Value>, AgentError> {
    let socket = context.helper_socket.clone();
    tokio::task::spawn_blocking(move || super::tenant::ask_helper_data(&socket, action))
        .await
        .map_err(|_| AgentError::new(ErrorCode::Internal, "the action was cancelled").retryable())?
}

/// `read_resolvers`.
pub async fn read_resolvers(
    context: Arc<super::tenant::TenantContext>,
    op: Operation,
) -> Result<Output, AgentError> {
    let Operation::ReadResolvers = op else {
        return Err(super::wrong_operation());
    };
    helper_answer(ask(&context, Action::ReadResolvers).await?)
}

/// `set_resolvers`: each one must answer first.
pub async fn set_resolvers(
    context: Arc<super::tenant::TenantContext>,
    op: Operation,
) -> Result<Output, AgentError> {
    let Operation::SetResolvers { servers } = op else {
        return Err(super::wrong_operation());
    };
    if servers.is_empty() || servers.len() > MAX_RESOLVERS {
        return Err(AgentError::new(
            ErrorCode::InvalidArguments,
            "give one to three resolvers",
        ));
    }
    let mut probes = tokio::task::JoinSet::new();
    for s in servers.clone() {
        probes.spawn(async move { (s, answers(s).await) });
    }
    let mut silent: Vec<IpAddr> = Vec::new();
    while let Some(done) = probes.join_next().await {
        match done {
            Ok((_, true)) => {}
            Ok((s, false)) => silent.push(s),
            Err(_) => {
                return Err(
                    AgentError::new(ErrorCode::Internal, "the check was cancelled").retryable(),
                );
            }
        }
    }
    if !silent.is_empty() {
        silent.sort_unstable();
        let list: Vec<String> = silent.iter().map(ToString::to_string).collect();
        return Err(AgentError::new(
            ErrorCode::InvalidArguments,
            format!("did not answer: {}", list.join(", ")),
        ));
    }
    helper_answer(
        ask(
            &context,
            Action::SetResolvers {
                servers: servers.iter().map(ToString::to_string).collect(),
            },
        )
        .await?,
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_question_and_its_answer() {
        let q = query(0xbeef);
        assert_eq!(&q[..4], &[0xbe, 0xef, 0x01, 0x00]);
        assert_eq!(q[12], 0);
        let mut reply = q.to_vec();
        reply[2] |= 0x80;
        assert!(answered(0xbeef, &reply));
        assert!(!answered(0xbeee, &reply), "another question's answer");
        reply[3] = 0x05;
        assert!(!answered(0xbeef, &reply), "refused");
        assert!(!answered(0xbeef, &q), "not an answer");
        assert!(!answered(0xbeef, &q[..5]));
    }

    #[tokio::test]
    async fn a_resolver_that_is_not_there_does_not_answer() {
        // A documentation address: nothing listens there.
        assert!(!answers("192.0.2.1".parse().unwrap()).await);
    }

    #[tokio::test]
    #[ignore = "needs the internet"]
    async fn a_public_resolver_answers() {
        assert!(answers("1.1.1.1".parse().unwrap()).await);
        assert!(answers("9.9.9.9".parse().unwrap()).await);
    }
}
