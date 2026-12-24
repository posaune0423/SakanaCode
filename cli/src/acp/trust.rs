//! Session-scoped repository trust elicitation and checked opening.

use std::path::Path;

use agent_client_protocol::v1::schema as acp;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::{Client, Error, ErrorCode, Result};
use sakanacode_core::session::{trust_signature, OpenSessionError};

use super::internal_error;

const TRUST_FIELD: &str = "trust";

/// Open a checked conversation, eliciting explicit repository trust when required.
pub(super) async fn open<T>(
    open: impl Fn() -> std::result::Result<T, OpenSessionError>,
    cwd: &Path,
    session_id: &acp::SessionId,
    connection: &ConnectionTo<Client>,
) -> Result<T> {
    let mut pending = open();
    loop {
        let signature = match pending {
            Ok(conversation) => return Ok(conversation),
            Err(OpenSessionError::TrustRequired { signature, .. }) => signature,
            Err(error) => return Err(open_error(error, cwd)),
        };
        let request = acp::CreateElicitationRequest::new(
            acp::ElicitationFormMode::new(
                acp::ElicitationSessionScope::new(session_id.clone()),
                acp::ElicitationSchema::new().property(
                    TRUST_FIELD,
                    acp::BooleanPropertySchema::new().title("Trust these repository prompts"),
                    true,
                ),
            ),
            format!(
                "Review the repository prompts (such as AGENTS.md and skills) in {}. Sakana Code may follow these instructions. Trust the reviewed contents for future sessions?",
                cwd.display()
            ),
        );
        let reply = connection.send_request(request).block_task().await.map_err(|_| {
            internal_error(format!(
                "Could not confirm repository trust in {}. Retry the prompt or review the instructions in the interactive CLI.",
                cwd.display()
            ))
        })?;
        if !approved(reply.action) {
            return Err(internal_error(format!(
                "Repository prompts in {} were not trusted",
                cwd.display()
            )));
        }
        // Check again before storing approval. A changed signature needs its
        // own answer, and an already trusted project can open immediately.
        pending = open();
        if matches!(&pending, Err(OpenSessionError::TrustRequired { signature: current, .. }) if *current == signature)
        {
            trust_signature(&signature).map_err(internal_error)?;
            pending = open();
        }
    }
}

/// Explain why the checked conversation open failed.
pub(super) fn open_error(error: OpenSessionError, cwd: &Path) -> Error {
    match error {
        OpenSessionError::SessionInUse { .. } => session_in_use(),
        OpenSessionError::TrustRequired { .. } => internal_error(format!(
            "Repository prompts in {} require trust. This ACP client does not support form elicitation. Run sakana in that directory to review them, then restart the ACP agent.",
            cwd.display()
        )),
    }
}

/// Report a saved session locked by another conversation.
pub(super) fn session_in_use() -> Error {
    Error::new(
        ErrorCode::INVALID_REQUEST,
        "This session is already open in another process",
    )
}

fn approved(action: acp::ElicitationAction) -> bool {
    let acp::ElicitationAction::Accept(accepted) = action else {
        return false;
    };
    matches!(
        accepted
            .content
            .as_ref()
            .and_then(|content| content.get(TRUST_FIELD)),
        Some(acp::ElicitationContentValue::Boolean(true))
    )
}
