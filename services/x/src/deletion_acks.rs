//! Consumption of Knowledge's deletion acknowledgements (XR-021 CONTRACTS.md R5-11).
//!
//! The `ratatoskr_events` stream drops its oldest messages, so a `social.source.removed.v1` fact
//! that Knowledge has not consumed in time would be lost. The service therefore keeps publishing it
//! until Knowledge answers with `knowledge.deletion.acknowledged.v1`, and this handler records the
//! answer. Every acknowledgement of every producer arrives here, so one that names no removal of
//! this service is skipped.
//!
//! A message that is not a valid acknowledgement from Knowledge cannot be attributed and
//! redelivery cannot fix it, so it is rejected. A database failure is redelivered.

use ratatoskr_event_envelope::EventEnvelope;
use ratatoskr_operation_contracts::{
    DeletionAckFamily, DeletionAckOutcome, DeletionAckRefusal, KnowledgeDeletionAcknowledged,
};
use ratatoskr_service_runtime::{BoxError, Handler, Incoming, Outcome};
use sqlx::PgTransaction;

use x_persistence::removal_acknowledgement::{self as removal, AckOutcome};

/// The only producer an acknowledgement may come from.
const KNOWLEDGE: &str = "ratatoskr-knowledge";

/// The counter of removals Knowledge refused.
const REFUSED_COUNTER: &str = "x_tombstone_refused_total";

/// Registers the counter, so an operator sees zero before the first refusal.
pub(crate) fn register_metrics() {
    metrics::counter!(REFUSED_COUNTER).increment(0);
}

/// Decodes and validates one message: the envelope must be Knowledge's
/// `knowledge.deletion.acknowledged.v1` for the tenant its payload names.
fn decode(payload: &[u8]) -> Option<KnowledgeDeletionAcknowledged> {
    let envelope = EventEnvelope::from_json(payload).ok()?;
    if envelope.producer.to_string() != KNOWLEDGE {
        return None;
    }
    let acknowledgement = envelope
        .payload_as::<KnowledgeDeletionAcknowledged>()
        .ok()?;
    (envelope.tenant_id.as_ref() == Some(&acknowledgement.owner)).then_some(acknowledgement)
}

/// The wire name of a refusal, a closed vocabulary that is safe to log.
fn refusal_class(refusal: Option<DeletionAckRefusal>) -> &'static str {
    match refusal {
        Some(DeletionAckRefusal::ForeignSubject) => "foreign_subject",
        _ => "unspecified",
    }
}

/// Records each acknowledgement on the removal that it names.
#[derive(Debug, Clone, Copy)]
pub struct DeletionAckHandler;

impl Handler for DeletionAckHandler {
    async fn handle(
        &self,
        transaction: &mut PgTransaction<'_>,
        message: &Incoming,
    ) -> Result<Outcome, BoxError> {
        let Some(acknowledgement) = decode(&message.payload) else {
            return Ok(Outcome::Rejected);
        };
        // Social removals are the only facts this service publishes; another family names a row of
        // a sibling producer.
        if acknowledgement.family != DeletionAckFamily::Social {
            return Ok(Outcome::Skipped);
        }
        let outcome = match acknowledgement.outcome {
            DeletionAckOutcome::Applied => AckOutcome::Applied,
            DeletionAckOutcome::Refused => AckOutcome::Refused,
            _ => return Ok(Outcome::Rejected),
        };
        let changed = removal::acknowledge(
            transaction,
            acknowledgement.acknowledged_event_id.0,
            &acknowledgement.owner.to_string(),
            outcome,
        )
        .await?;
        if !changed {
            return Ok(Outcome::Skipped);
        }
        if outcome == AckOutcome::Refused {
            // Ids and the refusal class only: the data stays in Knowledge and an operator must
            // look. A commit that fails after this line repeats both on the redelivery.
            tracing::error!(
                acknowledged_event_id = %acknowledgement.acknowledged_event_id.0,
                refusal = refusal_class(acknowledgement.refusal),
                "Knowledge refused a removal; the resend stopped and the data remains there"
            );
            metrics::counter!(REFUSED_COUNTER).increment(1);
        }
        Ok(Outcome::Applied)
    }
}
