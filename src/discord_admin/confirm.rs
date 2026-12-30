//! Compile-time proof that a Confirm click owns the pending write.
//!
//! [`VerifiedConfirm`] has private fields. The only constructor is
//! [`VerifiedConfirm::verify`], which runs after the pending token is taken
//! and checks that the clicker and guild match the stored plan.

use super::policy::PolicyError;
use crate::tools::PendingAction;

/// Proof that `invoker_id` and `guild_id` matched the pending Confirm payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerifiedConfirm {
    invoker_id: u64,
    guild_id: u64,
}

impl VerifiedConfirm {
    /// Build a proof after the pending token is taken. A mismatched invoker or
    /// guild cannot produce a [`VerifiedConfirm`].
    pub fn verify(
        pending: &PendingAction,
        invoker_id: u64,
        guild_id: u64,
    ) -> Result<Self, PolicyError> {
        Self::verify_ids(
            pending.invoker_id(),
            pending.guild_id(),
            invoker_id,
            guild_id,
        )
    }

    /// Same check against the ids stored on an admin pending record.
    pub fn verify_ids(
        pending_invoker: u64,
        pending_guild: u64,
        invoker_id: u64,
        guild_id: u64,
    ) -> Result<Self, PolicyError> {
        if pending_invoker != invoker_id {
            return Err(PolicyError::Denied(
                "only the person who asked can confirm this".into(),
            ));
        }
        if pending_guild != guild_id {
            return Err(PolicyError::Denied(
                "that confirmation belongs to a different server".into(),
            ));
        }
        Ok(Self {
            invoker_id,
            guild_id,
        })
    }

    pub fn invoker_id(self) -> u64 {
        self.invoker_id
    }

    pub fn guild_id(self) -> u64 {
        self.guild_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discord_admin::AdminPending;
    use crate::tools::PendingAction;

    fn pending(invoker_id: u64, guild_id: u64) -> PendingAction {
        PendingAction::DiscordAdmin(AdminPending {
            invoker_id,
            guild_id,
            channel_id: 50,
            perm_channel_id: 50,
            summary: "Delete channel `scratch`.".into(),
            action: crate::discord_admin::actions::AdminAction::DeleteChannel { channel_id: 51 },
        })
    }

    #[test]
    fn verified_confirm_accepts_matching_invoker_and_guild() {
        let proof = VerifiedConfirm::verify(&pending(7, 1), 7, 1).expect("matching click");
        assert_eq!(proof.invoker_id(), 7);
        assert_eq!(proof.guild_id(), 1);
    }

    #[test]
    fn verified_confirm_rejects_mismatched_invoker() {
        let err = VerifiedConfirm::verify(&pending(7, 1), 8, 1).unwrap_err();
        assert!(err.into_tool_text().contains("person who asked"));
    }

    #[test]
    fn verified_confirm_rejects_mismatched_guild() {
        let err = VerifiedConfirm::verify(&pending(7, 1), 7, 99).unwrap_err();
        assert!(err.into_tool_text().contains("different server"));
    }
}
