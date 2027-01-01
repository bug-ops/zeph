// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

#![expect(clippy::expect_used, reason = "a failed fixture step fails the test")]

//! An in-process `serve_connection` server with a given auto-approve ceiling.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use acp::v1::schema::{SessionConfigOption, SessionId};
use agent_client_protocol as acp;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use zeph_acp::{AcpServerConfig, AgentSpawner, serve_connection};
use zeph_config::AcpAutoApproveLevel;

pub type Cx = acp::v1::ConnectionTo<acp::Agent>;

pub struct Db(tempfile::TempDir);

impl Db {
    pub fn new() -> Self {
        Self(tempfile::tempdir().expect("tempdir"))
    }
}

pub async fn serve(db: &Db, ceiling: AcpAutoApproveLevel, client: impl AsyncFnOnce(Cx, PathBuf)) {
    let spawner: AgentSpawner = Arc::new(|channel, _ctx, _session| {
        Box::pin(async move {
            drop(channel);
        })
    });
    let config = AcpServerConfig {
        agent_name: "ceiling".to_owned(),
        agent_version: "0.0.1".to_owned(),
        max_sessions: 8,
        sqlite_path: Some(db.0.path().join("acp.db").display().to_string()),
        network_auto_approve: ceiling,
        ..AcpServerConfig::default()
    };
    let cwd = db.0.path().to_path_buf();
    tokio::task::LocalSet::new()
        .run_until(async {
            let (server, peer) = tokio::io::duplex(64 * 1024);
            let (server_read, server_write) = tokio::io::split(server);
            let (client_read, client_write) = tokio::io::split(peer);
            let server = serve_connection(
                spawner,
                config,
                server_write.compat_write(),
                server_read.compat(),
                "acp-local".to_owned(),
            );
            let transport =
                acp::ByteStreams::new(client_write.compat_write(), client_read.compat());
            let client = acp::Client.v1().connect_with(transport, async |cx: Cx| {
                cx.send_request(acp::v1::schema::InitializeRequest::new(
                    acp::schema::ProtocolVersion::LATEST,
                ))
                .block_task()
                .await?;
                client(cx, cwd).await;
                Ok(())
            });
            tokio::select! {
                result = server => panic!("server ended first: {result:?}"),
                result = client => result.expect("client"),
            }
        })
        .await;
}

pub struct Session {
    pub id: SessionId,
    pub options: Vec<SessionConfigOption>,
}

impl Session {
    pub async fn new(cx: &Cx, cwd: &Path) -> Self {
        let created = cx
            .send_request(acp::v1::schema::NewSessionRequest::new(cwd))
            .block_task()
            .await
            .expect("session/new");
        Self {
            id: created.session_id,
            options: created.config_options.unwrap_or_default(),
        }
    }

    pub async fn set(
        &self,
        cx: &Cx,
        id: &'static str,
        value: &'static str,
    ) -> acp::Result<Vec<SessionConfigOption>> {
        cx.send_request(acp::v1::schema::SetSessionConfigOptionRequest::new(
            self.id.clone(),
            id,
            value,
        ))
        .block_task()
        .await
        .map(|response| response.config_options)
    }

    pub async fn close(&self, cx: &Cx) {
        cx.send_request(acp::v1::schema::CloseSessionRequest::new(self.id.clone()))
            .block_task()
            .await
            .expect("session/close");
    }
}

pub async fn load(
    cx: &Cx,
    cwd: &Path,
    id: &SessionId,
    initial: Option<(&'static str, &'static str)>,
) -> Vec<SessionConfigOption> {
    let initial: Vec<_> = initial
        .into_iter()
        .map(|(id, value)| {
            acp::v1::schema::InitialSessionConfigOption::new(
                id,
                acp::v1::schema::SessionConfigOptionValue::value_id(value),
            )
        })
        .collect();
    cx.send_request(
        acp::v1::schema::LoadSessionRequest::new(id.clone(), cwd).config_options(initial),
    )
    .block_task()
    .await
    .expect("session/load")
    .config_options
    .unwrap_or_default()
}

pub async fn query(cx: &Cx, cwd: &Path, id: &SessionId) -> Vec<SessionConfigOption> {
    cx.send_request(acp::v1::schema::SessionOptionsRequest::new(cwd).session_id(id.clone()))
        .block_task()
        .await
        .expect("session/options")
        .config_options
        .unwrap_or_default()
}

fn select<'a>(
    options: &'a [SessionConfigOption],
    id: &str,
) -> &'a acp::v1::schema::SessionConfigSelect {
    options
        .iter()
        .find(|option| option.id.0.as_ref() == id)
        .and_then(|option| match &option.kind {
            acp::v1::schema::SessionConfigKind::Select(select) => Some(select),
            _ => None,
        })
        .expect("select option is advertised")
}

pub fn auto_approve(options: &[SessionConfigOption]) -> String {
    select(options, "auto_approve").current_value.0.to_string()
}

pub fn offered(options: &[SessionConfigOption], id: &str) -> Vec<String> {
    match &select(options, id).options {
        acp::v1::schema::SessionConfigSelectOptions::Ungrouped(values) => {
            values.iter().map(|v| v.value.0.to_string()).collect()
        }
        _ => panic!("ungrouped options expected"),
    }
}
