// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Session config options around session setup: the `session/options` query and the initial
//! `configOptions` of `session/new`, `session/load`, `session/resume` and `session/fork`.

use std::collections::HashSet;
use std::sync::atomic::Ordering;

use agent_client_protocol as acp;

use super::helpers::{DEFAULT_MODE_ID, build_config_options, build_mode_state};
use super::{SessionEntry, ZephAcpAgentState};

/// Initial config option values of a session setup request, with no `configId` set twice.
#[derive(Debug, Clone, Copy)]
pub(super) struct InitialOptions<'a>(&'a [acp::v1::schema::InitialSessionConfigOption]);

impl<'a> InitialOptions<'a> {
    /// Validate the `configOptions` field of a session setup request.
    ///
    /// # Errors
    ///
    /// Returns `invalid_params` when two entries have the same `configId`.
    pub(super) fn parse(
        options: &'a [acp::v1::schema::InitialSessionConfigOption],
    ) -> acp::Result<Self> {
        let mut seen = HashSet::new();
        if let Some(repeated) = options.iter().find(|o| !seen.insert(&o.config_id.0)) {
            return Err(acp::Error::invalid_params()
                .data(format!("configId `{}` is set twice", repeated.config_id.0)));
        }
        Ok(Self(options))
    }
}

impl ZephAcpAgentState {
    /// The config options of `entry` with its current values.
    pub(super) fn entry_config_options(
        &self,
        entry: &SessionEntry,
    ) -> Vec<acp::v1::schema::SessionConfigOption> {
        build_config_options(
            &self.available_models_snapshot(),
            entry.current_model.lock().as_deref(),
            self.session_default_model,
            entry.thinking_enabled.load(Ordering::Relaxed),
            *entry.auto_approve_level.read(),
            self.auto_approve_ceiling,
            *entry.temperature_preset.lock(),
        )
    }

    /// Apply `options` to `entry` in order. An entry the session cannot take (unknown `configId`,
    /// wrong type, value not accepted) is ignored, as the protocol requires.
    pub(super) fn apply_initial_options(
        &self,
        entry: &SessionEntry,
        options: InitialOptions<'_>,
        session_id: &acp::v1::schema::SessionId,
    ) {
        for option in options.0 {
            let config_id = option.config_id.0.as_ref();
            let Some(value) = option.value.as_value_id() else {
                tracing::debug!(%session_id, config_id, "ignored non-select initial config option");
                continue;
            };
            if let Err(error) = self.apply_session_config(entry, config_id, &value.0, session_id) {
                tracing::debug!(%session_id, config_id, %error, "ignored initial config option");
            }
        }
    }

    /// Apply `options` to a live session and return its config options; `None` when it is gone.
    pub(super) fn configure_live_session(
        &self,
        session_id: &acp::v1::schema::SessionId,
        options: InitialOptions<'_>,
    ) -> Option<Vec<acp::v1::schema::SessionConfigOption>> {
        let sessions = self.sessions.lock();
        let entry = sessions.get(session_id)?;
        self.apply_initial_options(entry, options, session_id);
        Some(self.entry_config_options(entry))
    }

    /// Answer `session/options` without creating, resuming or changing a session.
    ///
    /// Without a `sessionId` the response holds the defaults of a new session. With one it holds
    /// the values of the live session, or those `session/load` and `session/resume` would restore.
    ///
    /// # Errors
    ///
    /// Returns `resource_not_found` for an unknown session and `invalid_params` for an additional
    /// directory outside the allowlist.
    #[tracing::instrument(skip_all, name = "acp.handler.session_options")]
    pub(crate) async fn do_session_options(
        &self,
        args: acp::v1::schema::SessionOptionsRequest,
    ) -> acp::Result<acp::v1::schema::SessionOptionsResponse> {
        self.ensure_open()?;
        self.validate_additional_directories(&args.additional_directories)
            .await?;
        let (model, seed) = match &args.session_id {
            Some(session_id) => {
                self.ensure_session_known(session_id).await?;
                self.inherited_session_config(session_id).await
            }
            None => self.default_session_config(),
        };
        let mode_id = args
            .session_id
            .as_ref()
            .and_then(|id| {
                self.sessions
                    .lock()
                    .get(id)
                    .map(|entry| entry.current_mode.lock().clone())
            })
            .unwrap_or_else(|| acp::v1::schema::SessionModeId::new(DEFAULT_MODE_ID));
        let config_options = build_config_options(
            &self.available_models_snapshot(),
            model.as_deref(),
            self.session_default_model,
            seed.thinking_enabled,
            *seed.auto_approve_level.read(),
            self.auto_approve_ceiling,
            seed.temperature_preset,
        );
        Ok(acp::v1::schema::SessionOptionsResponse::new()
            .modes(build_mode_state(&mode_id))
            .config_options(config_options))
    }

    /// Fail unless `session_id` is live or stored for this connection's owner. Unlike the claim
    /// of `session/load`, this does not change the stored row.
    async fn ensure_session_known(
        &self,
        session_id: &acp::v1::schema::SessionId,
    ) -> acp::Result<()> {
        if self.sessions.lock().contains_key(session_id) {
            return Ok(());
        }
        let stored = match &self.store {
            Some(store) => store
                .get_acp_session_info_for_owner(&session_id.to_string(), &self.owner_key)
                .await
                .map_err(|error| {
                    tracing::warn!(%error, %session_id, "failed to check ACP session existence");
                    acp::Error::internal_error().data("internal error")
                })?
                .is_some(),
            None => false,
        };
        if stored {
            Ok(())
        } else {
            Err(acp::Error::new(
                acp::v1::schema::ErrorCode::ResourceNotFound,
                "Resource not found",
            ))
        }
    }
}
