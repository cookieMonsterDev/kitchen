//! A panic is a mistake of sous-push. It ends the delivery or the message that it is about, and nothing
//! else of the node.

use std::panic::{AssertUnwindSafe, catch_unwind};

use tracing::error;

use crate::{
    model::MessageId,
    reason::{Reason, Refusal},
};

/// Does `work` for a message, and refuses it when that panics. Whatever `work` changes must be fine
/// after each of its steps.
pub fn guarded<T>(id: MessageId, work: impl FnOnce() -> Result<T, Refusal>) -> Result<T, Refusal> {
    catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|_| {
        log_mistake(id);
        Err(Reason::InternalError.into())
    })
}

/// Without the text of the panic, which can quote the message.
pub fn log_mistake(id: MessageId) {
    error!(message_id = %id, "sous-push made a mistake while it handled a message");
}
